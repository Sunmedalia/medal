use std::collections::BTreeMap;

use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use serde_json::Value;

use crate::http::classify_stream_error;

#[derive(Debug, Clone)]
enum ActiveBlock {
    Text,
    Thinking,
    ToolUse(ToolCallId),
    Other,
}

/// 纯增量 Anthropic SSE 状态机，便于独立离线验证分片事件与错误映射。
#[derive(Debug, Default)]
pub(crate) struct AnthropicSseParser {
    blocks: BTreeMap<usize, ActiveBlock>,
    stop_reason: Option<StopReason>,
    /// 已通过 `Usage` 事件上报过的累计 `output_tokens`，防止 `message_delta` 累计值被重复累加。
    emitted_output_tokens: u64,
    done_emitted: bool,
}

impl AnthropicSseParser {
    pub(crate) fn feed(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || event_name == "ping" {
            return Ok(Vec::new());
        }

        let payload: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid Anthropic SSE JSON on '{event_name}': {err}"),
            })?;

        // 兼容省略 `event:` 行或统一发送 `event: message` 的网关/代理：回退读取 `payload["type"]`。
        let effective_event = if event_name.is_empty() || event_name == "message" {
            payload["type"].as_str().unwrap_or("")
        } else {
            event_name
        };

        match effective_event {
            "error" => Err(parse_stream_error(&payload)),
            "message_start" => Ok(self.handle_message_start(&payload)),
            "content_block_start" => self.handle_block_start(&payload),
            "content_block_delta" => self.handle_block_delta(&payload),
            "content_block_stop" => Ok(self.handle_block_stop(&payload)),
            "message_delta" => self.handle_message_delta(&payload),
            "message_stop" => {
                if self.done_emitted {
                    Ok(Vec::new())
                } else {
                    self.done_emitted = true;
                    Ok(vec![ModelStreamEvent::Done {
                        stop_reason: self.stop_reason.unwrap_or(StopReason::EndTurn),
                    }])
                }
            }
            _ => Ok(Vec::new()),
        }
    }

    fn handle_block_start(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let index = usize::try_from(payload["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        let block = &payload["content_block"];
        let kind = block["type"].as_str().unwrap_or("");
        let mut out = Vec::new();

        match kind {
            "text" => {
                self.blocks.insert(index, ActiveBlock::Text);
                if let Some(initial) = block["text"].as_str()
                    && !initial.is_empty()
                {
                    out.push(ModelStreamEvent::TextDelta(initial.to_owned()));
                }
            }
            "thinking" => {
                self.blocks.insert(index, ActiveBlock::Thinking);
                if let Some(initial) = block["thinking"].as_str()
                    && !initial.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingDelta(initial.to_owned()));
                }
            }
            "redacted_thinking" => {
                self.blocks.insert(index, ActiveBlock::Other);
                out.push(ModelStreamEvent::RedactedThinking);
                if let Some(sig) = block["data"].as_str()
                    && !sig.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingSignature(sig.to_owned()));
                }
            }
            "tool_use" => {
                let raw_id = block["id"].as_str().unwrap_or("");
                let call_id =
                    ToolCallId::new(raw_id).map_err(|err| ProviderError::StreamCorrupted {
                        message: format!("missing or invalid tool_use id: {err}"),
                    })?;
                let name = block["name"].as_str().unwrap_or("").to_owned();
                self.blocks
                    .insert(index, ActiveBlock::ToolUse(call_id.clone()));
                out.push(ModelStreamEvent::ToolCallStart { id: call_id, name });
            }
            _ => {
                self.blocks.insert(index, ActiveBlock::Other);
            }
        }

        Ok(out)
    }

    fn handle_block_delta(&self, payload: &Value) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let index = usize::try_from(payload["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        let delta = &payload["delta"];
        let kind = delta["type"].as_str().unwrap_or("");

        match kind {
            "text_delta" => Ok(delta["text"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| vec![ModelStreamEvent::TextDelta(s.to_owned())])
                .unwrap_or_default()),
            "thinking_delta" => Ok(delta["thinking"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| vec![ModelStreamEvent::ThinkingDelta(s.to_owned())])
                .unwrap_or_default()),
            "signature_delta" => Ok(delta["signature"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| vec![ModelStreamEvent::ThinkingSignature(s.to_owned())])
                .unwrap_or_default()),
            "input_json_delta" => {
                let Some(ActiveBlock::ToolUse(call_id)) = self.blocks.get(&index) else {
                    return Err(ProviderError::StreamCorrupted {
                        message: format!("received input_json_delta for non-tool block {index}"),
                    });
                };
                Ok(delta["partial_json"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        vec![ModelStreamEvent::ToolCallArgsDelta {
                            id: call_id.clone(),
                            delta: s.to_owned(),
                        }]
                    })
                    .unwrap_or_default())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn handle_block_stop(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let index = usize::try_from(payload["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        match self.blocks.remove(&index) {
            Some(ActiveBlock::ToolUse(id)) => vec![ModelStreamEvent::ToolCallEnd { id }],
            _ => Vec::new(),
        }
    }

    fn handle_message_delta(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        if let Some(reason_str) = payload["delta"]["stop_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if reason_str == "model_context_window_exceeded" {
                return Err(ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message: "Anthropic stopped with model_context_window_exceeded".to_owned(),
                });
            }
            self.stop_reason = Some(map_stop_reason(reason_str));
        }

        let mut out = Vec::new();
        if let Some(usage_obj) = payload["usage"].as_object() {
            let cumulative_output = usage_obj
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let delta_output = cumulative_output.saturating_sub(self.emitted_output_tokens);
            if delta_output > 0 {
                self.emitted_output_tokens = cumulative_output;
                out.push(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 0,
                    output_tokens: delta_output,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }));
            }
        }
        Ok(out)
    }

    fn handle_message_start(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let Some(usage) = payload["message"]["usage"].as_object() else {
            return Vec::new();
        };
        let initial_output = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.emitted_output_tokens = self.emitted_output_tokens.max(initial_output);
        let parsed = TokenUsage {
            input_tokens: usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: initial_output,
            cache_read_tokens: usage
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_write_tokens: usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        };
        vec![ModelStreamEvent::Usage(parsed)]
    }

    /// 流正常 EOF 兜底：当代理在 `message_delta` 之后、`message_stop` 之前断开连接，且所有已开启的
    /// content block 均已收到 `content_block_stop` 时，优雅补发 `Done { stop_reason }`；
    /// 若仍有未闭合内容块或未收到 `stop_reason`，则不伪造 `Done`，交由上层按截断流处理。
    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted || !self.blocks.is_empty() {
            return Vec::new();
        }
        let Some(stop_reason) = self.stop_reason else {
            return Vec::new();
        };
        self.done_emitted = true;
        vec![ModelStreamEvent::Done { stop_reason }]
    }
}

fn parse_stream_error(payload: &Value) -> ProviderError {
    let err_type = payload["error"]["type"].as_str().unwrap_or("api_error");
    let err_code = payload["error"]["code"].as_str().unwrap_or("");
    let status = payload["error"]["status"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok());
    let message = payload["error"]["message"]
        .as_str()
        .unwrap_or("Anthropic stream error")
        .to_owned();

    classify_stream_error(err_type, err_code, status, message)
}

fn map_stop_reason(raw: &str) -> StopReason {
    match raw {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::Refusal,
        "pause_turn" => StopReason::PauseTurn,
        _ => StopReason::EndTurn,
    }
}
