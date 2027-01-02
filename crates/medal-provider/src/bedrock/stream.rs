use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt, stream};
use medal_core::{BoxStream, ModelStreamEvent, ProviderError};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use serde_json::Value;

/// 单个解码后的 AWS EventStream 帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EventStreamFrame {
    pub(super) headers: BTreeMap<String, String>,
    pub(super) payload: Vec<u8>,
}

/// 增量 AWS EventStream 二进制帧解码器（纯安全 Rust，支持任意 TCP 分片）。
#[derive(Debug, Default)]
pub(super) struct EventStreamDecoder {
    buf: BytesMut,
}

impl EventStreamDecoder {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<EventStreamFrame>, ProviderError> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while self.buf.len() >= 12 {
            let total_len =
                u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            let headers_len =
                u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
            if !(16..=16 * 1024 * 1024).contains(&total_len) {
                return Err(ProviderError::StreamCorrupted {
                    message: format!("invalid AWS EventStream frame length: {total_len}"),
                });
            }
            let expected_prelude_crc =
                u32::from_be_bytes([self.buf[8], self.buf[9], self.buf[10], self.buf[11]]);
            let actual_prelude_crc = ieee_crc32(&self.buf[..8]);
            if actual_prelude_crc != expected_prelude_crc {
                return Err(ProviderError::StreamCorrupted {
                    message: format!(
                        "AWS EventStream prelude CRC32 mismatch (expected {expected_prelude_crc:#010x}, got {actual_prelude_crc:#010x})"
                    ),
                });
            }
            if self.buf.len() < total_len {
                break;
            }
            let frame_bytes = self.buf.split_to(total_len);
            let payload_end = total_len.saturating_sub(4);
            let expected_msg_crc = u32::from_be_bytes([
                frame_bytes[payload_end],
                frame_bytes[payload_end + 1],
                frame_bytes[payload_end + 2],
                frame_bytes[payload_end + 3],
            ]);
            let actual_msg_crc = ieee_crc32(&frame_bytes[..payload_end]);
            if actual_msg_crc != expected_msg_crc {
                return Err(ProviderError::StreamCorrupted {
                    message: format!(
                        "AWS EventStream message CRC32 mismatch (expected {expected_msg_crc:#010x}, got {actual_msg_crc:#010x})"
                    ),
                });
            }
            let headers_start = 12usize;
            let headers_end = headers_start.saturating_add(headers_len);
            if headers_end > payload_end {
                return Err(ProviderError::StreamCorrupted {
                    message: "AWS EventStream headers exceed frame bounds".to_owned(),
                });
            }
            let headers = parse_eventstream_headers(&frame_bytes[headers_start..headers_end])?;
            let payload = frame_bytes[headers_end..payload_end].to_vec();
            frames.push(EventStreamFrame { headers, payload });
        }
        Ok(frames)
    }
}

/// 4 路查表法（Slice-by-4）IEEE 802.3 CRC32 常量查找表（零 `unsafe`、编译期生成）。
const CRC32_TABLES: [[u32; 256]; 4] = {
    let mut tables = [[0u32; 256]; 4];
    let mut i = 0u32;
    while i < 256 {
        let mut crc = i;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            bit += 1;
        }
        tables[0][i as usize] = crc;
        i += 1;
    }
    let mut t = 1usize;
    while t < 4 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
};

/// 纯安全 Rust IEEE 802.3 CRC32 计算（Slice-by-4 查表加速，用于 AWS EventStream prelude/message 帧校验）。
pub(super) fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        let word = crc ^ u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        crc = CRC32_TABLES[3][(word & 0xFF) as usize]
            ^ CRC32_TABLES[2][((word >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((word >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][(word >> 24) as usize];
    }
    for &byte in chunks.remainder() {
        crc = (crc >> 8) ^ CRC32_TABLES[0][((crc ^ u32::from(byte)) & 0xFF) as usize];
    }
    !crc
}

fn parse_eventstream_headers(raw: &[u8]) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut headers = BTreeMap::new();
    let mut i = 0usize;
    while i < raw.len() {
        let name_len = usize::from(raw[i]);
        i += 1;
        if i + name_len + 1 > raw.len() {
            return Err(ProviderError::StreamCorrupted {
                message: "truncated EventStream header name".to_owned(),
            });
        }
        let name = String::from_utf8_lossy(&raw[i..i + name_len]).into_owned();
        i += name_len;
        let value_type = raw[i];
        i += 1;
        match value_type {
            0 | 1 => {} // bool true/false (0 extra bytes)
            2 => i = i.saturating_add(1),
            3 => i = i.saturating_add(2),
            4 => i = i.saturating_add(4),
            5 | 8 => i = i.saturating_add(8),
            6 | 7 => {
                if i + 2 > raw.len() {
                    return Err(ProviderError::StreamCorrupted {
                        message: "truncated EventStream string/bytes header".to_owned(),
                    });
                }
                let val_len = usize::from(u16::from_be_bytes([raw[i], raw[i + 1]]));
                i += 2;
                if i + val_len > raw.len() {
                    return Err(ProviderError::StreamCorrupted {
                        message: "truncated EventStream string/bytes value".to_owned(),
                    });
                }
                if value_type == 7 {
                    let val = String::from_utf8_lossy(&raw[i..i + val_len]).into_owned();
                    headers.insert(name, val);
                }
                i += val_len;
            }
            9 => i = i.saturating_add(16),
            other => {
                return Err(ProviderError::StreamCorrupted {
                    message: format!("unknown EventStream header type {other}"),
                });
            }
        }
    }
    Ok(headers)
}

#[derive(Debug, Default)]
pub(super) struct BedrockConverseParser {
    active_tools: BTreeMap<u64, ToolCallId>,
    done_emitted: bool,
}

impl BedrockConverseParser {
    pub(super) fn feed_frame(
        &mut self,
        frame: &EventStreamFrame,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let msg_type = frame.headers.get(":message-type").map(String::as_str);
        if msg_type == Some("exception") {
            let text = String::from_utf8_lossy(&frame.payload);
            return Err(ProviderError::Transient {
                status: None,
                message: format!("Bedrock stream exception: {text}"),
            });
        }
        let event_type = frame.headers.get(":event-type").map_or("", String::as_str);
        if frame.payload.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_slice(&frame.payload).map_err(|err| {
            ProviderError::StreamCorrupted {
                message: format!("invalid Bedrock JSON payload for '{event_type}': {err}"),
            }
        })?;

        let mut events = Vec::new();
        match event_type {
            "contentBlockStart" => {
                let idx = val["contentBlockIndex"].as_u64().unwrap_or(0);
                if let Some(tu) = val["start"].get("toolUse")
                    && let (Some(id), Some(name)) = (tu["toolUseId"].as_str(), tu["name"].as_str())
                {
                    let call_id =
                        ToolCallId::new(id).map_err(|err| ProviderError::StreamCorrupted {
                            message: err.to_string(),
                        })?;
                    self.active_tools.insert(idx, call_id.clone());
                    events.push(ModelStreamEvent::ToolCallStart {
                        id: call_id,
                        name: name.to_owned(),
                    });
                }
            }
            "contentBlockDelta" => {
                let idx = val["contentBlockIndex"].as_u64().unwrap_or(0);
                let delta = &val["delta"];
                if let Some(text) = delta["text"].as_str()
                    && !text.is_empty()
                {
                    events.push(ModelStreamEvent::TextDelta(text.to_owned()));
                }
                if let Some(reasoning) = delta.get("reasoningContent") {
                    if let Some(text) = reasoning["text"].as_str()
                        && !text.is_empty()
                    {
                        events.push(ModelStreamEvent::ThinkingDelta(text.to_owned()));
                    }
                    if let Some(sig) = reasoning["signature"].as_str()
                        && !sig.is_empty()
                    {
                        events.push(ModelStreamEvent::ThinkingSignature(sig.to_owned()));
                    }
                }
                if let Some(input_delta) = delta["toolUse"]["input"].as_str()
                    && let Some(call_id) = self.active_tools.get(&idx)
                {
                    events.push(ModelStreamEvent::ToolCallArgsDelta {
                        id: call_id.clone(),
                        delta: input_delta.to_owned(),
                    });
                }
            }
            "contentBlockStop" => {
                let idx = val["contentBlockIndex"].as_u64().unwrap_or(0);
                if let Some(call_id) = self.active_tools.remove(&idx) {
                    events.push(ModelStreamEvent::ToolCallEnd { id: call_id });
                }
            }
            "metadata" => {
                if let Some(u) = val.get("usage") {
                    let usage = TokenUsage {
                        input_tokens: u["inputTokens"].as_u64().unwrap_or(0),
                        output_tokens: u["outputTokens"].as_u64().unwrap_or(0),
                        cache_read_tokens: u["cacheReadInputTokens"].as_u64().unwrap_or(0),
                        cache_write_tokens: u["cacheWriteInputTokens"].as_u64().unwrap_or(0),
                    };
                    if !usage.is_empty() {
                        events.push(ModelStreamEvent::Usage(usage));
                    }
                }
            }
            "messageStop" => {
                let stop_reason = match val["stopReason"].as_str().unwrap_or("end_turn") {
                    "tool_use" => StopReason::ToolUse,
                    "max_tokens" => StopReason::MaxTokens,
                    "stop_sequence" => StopReason::StopSequence,
                    "guardrail_intervened" | "content_filtered" => StopReason::Refusal,
                    _ => StopReason::EndTurn,
                };
                self.done_emitted = true;
                events.push(ModelStreamEvent::Done { stop_reason });
            }
            _ => {}
        }
        Ok(events)
    }

    pub(super) const fn is_done(&self) -> bool {
        self.done_emitted
    }
}

pub(super) fn drive_bedrock_eventstream<St>(
    byte_stream: St,
    idle_timeout: Duration,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
{
    type RawPin = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>;
    let pinned: RawPin = Box::pin(byte_stream);
    let decoder = EventStreamDecoder::default();
    let parser = BedrockConverseParser::default();
    let queue: VecDeque<Result<ModelStreamEvent, ProviderError>> = VecDeque::new();

    Box::pin(stream::unfold(
        (pinned, idle_timeout, decoder, parser, queue, false),
        move |(mut bytes, timeout, mut decoder, mut parser, mut queue, mut done)| async move {
            loop {
                if let Some(item) = queue.pop_front() {
                    return Some((item, (bytes, timeout, decoder, parser, queue, done)));
                }
                if done {
                    return None;
                }
                match tokio::time::timeout(timeout, bytes.next()).await {
                    Ok(Some(Ok(chunk))) => match decoder.push(&chunk) {
                        Ok(frames) => {
                            for frame in frames {
                                match parser.feed_frame(&frame) {
                                    Ok(evts) => queue.extend(evts.into_iter().map(Ok)),
                                    Err(err) => {
                                        done = true;
                                        queue.push_back(Err(err));
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            done = true;
                            queue.push_back(Err(err));
                        }
                    },
                    Ok(Some(Err(err))) => {
                        done = true;
                        queue.push_back(Err(err));
                    }
                    Ok(None) => {
                        done = true;
                        if !parser.is_done() {
                            queue.push_back(Err(ProviderError::StreamInterrupted {
                                message: "Bedrock EventStream ended prematurely before messageStop"
                                    .to_owned(),
                            }));
                        }
                        if queue.is_empty() {
                            return None;
                        }
                    }
                    Err(_) => {
                        done = true;
                        queue.push_back(Err(ProviderError::Transient {
                            status: None,
                            message: "Bedrock EventStream idle timeout".to_owned(),
                        }));
                    }
                }
            }
        },
    ))
}

#[cfg(test)]
mod perf_tests {
    use std::time::Instant;

    use super::ieee_crc32;

    #[test]
    #[ignore = "micro-benchmark for Bedrock EventStream IEEE CRC32"]
    fn bench_bedrock_ieee_crc32() {
        let payload: Vec<u8> = (0..16 * 1024 * 1024)
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect();
        let mut samples = Vec::new();
        let mut last = 0u32;
        for _ in 0..9 {
            let t = Instant::now();
            last ^= ieee_crc32(&payload);
            samples.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        std::hint::black_box(last);
        samples.sort_by(f64::total_cmp);
        println!(
            "BENCH_BEDROCK crc32_16mib_ms={:.3} checksum={last:#010x}",
            samples[samples.len() / 2]
        );
    }
}
