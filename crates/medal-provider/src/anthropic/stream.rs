use std::collections::BTreeMap;

use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use serde::Deserialize;

use crate::http::{
    LenientCowStr, LenientErrorCode, LenientMap, classify_stream_error,
    deserialize_opt_string_lenient, deserialize_opt_u64_lenient,
};

#[derive(Debug, Clone)]
enum ActiveBlock {
    Text,
    Thinking,
    ToolUse(ToolCallId),
    Other,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicSsePayload<'a> {
    #[serde(rename = "type", default, borrow)]
    event_type: LenientCowStr<'a>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    index: Option<u64>,
    #[serde(default, borrow)]
    content_block: LenientMap<AnthropicContentBlock<'a>>,
    #[serde(default, borrow)]
    delta: LenientMap<AnthropicDelta<'a>>,
    #[serde(default)]
    usage: LenientMap<AnthropicUsage>,
    #[serde(default)]
    message: LenientMap<AnthropicMessageStart>,
    #[serde(default, borrow)]
    error: LenientMap<AnthropicErrorObj<'a>>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicContentBlock<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: LenientCowStr<'a>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    text: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    thinking: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    data: Option<String>,
    #[serde(default, borrow)]
    id: LenientCowStr<'a>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicDelta<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: LenientCowStr<'a>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    text: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    thinking: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    signature: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    partial_json: Option<String>,
    #[serde(default, borrow)]
    stop_reason: LenientCowStr<'a>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicUsage {
    #[serde(
        rename = "input_tokens",
        default,
        deserialize_with = "deserialize_opt_u64_lenient"
    )]
    input: Option<u64>,
    #[serde(
        rename = "output_tokens",
        default,
        deserialize_with = "deserialize_opt_u64_lenient"
    )]
    output: Option<u64>,
    #[serde(
        rename = "cache_read_input_tokens",
        default,
        deserialize_with = "deserialize_opt_u64_lenient"
    )]
    cache_read: Option<u64>,
    #[serde(
        rename = "cache_creation_input_tokens",
        default,
        deserialize_with = "deserialize_opt_u64_lenient"
    )]
    cache_creation: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicMessageStart {
    #[serde(default)]
    usage: LenientMap<AnthropicUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicErrorObj<'a> {
    #[serde(rename = "type", default, borrow)]
    err_type: LenientCowStr<'a>,
    #[serde(default, borrow)]
    code: Option<LenientErrorCode<'a>>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    status: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    message: Option<String>,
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
        let mut out = Vec::new();
        self.feed_into(event_name, data, &mut out)?;
        Ok(out)
    }

    pub(crate) fn feed_into(
        &mut self,
        event_name: &str,
        data: &str,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || event_name == "ping" {
            return Ok(());
        }

        let payload = serde_json::from_str::<LenientMap<AnthropicSsePayload<'_>>>(trimmed)
            .map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid Anthropic SSE JSON on '{event_name}': {err}"),
            })?
            .0
            .unwrap_or_default();

        // 兼容省略 `event:` 行或统一发送 `event: message` 的网关/代理：回退读取 `payload["type"]`。
        let effective_event = if event_name.is_empty() || event_name == "message" {
            payload.event_type.as_deref().unwrap_or("")
        } else {
            event_name
        };

        match effective_event {
            "error" => Err(parse_stream_error(payload.error.0)),
            "message_start" => {
                self.handle_message_start(payload.message.0, out);
                Ok(())
            }
            "content_block_start" => {
                self.handle_block_start(payload.index, payload.content_block.0, out)
            }
            "content_block_delta" => self.handle_block_delta(payload.index, payload.delta.0, out),
            "content_block_stop" => {
                self.handle_block_stop(payload.index, out);
                Ok(())
            }
            "message_delta" => {
                self.handle_message_delta(payload.delta.0.as_ref(), payload.usage.0, out)
            }
            "message_stop" => {
                if !self.done_emitted {
                    self.done_emitted = true;
                    out.push(ModelStreamEvent::Done {
                        stop_reason: self.stop_reason.unwrap_or(StopReason::EndTurn),
                    });
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn handle_block_start(
        &mut self,
        raw_index: Option<u64>,
        block: Option<AnthropicContentBlock<'_>>,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let index = usize::try_from(raw_index.unwrap_or(0)).unwrap_or(0);
        let Some(block) = block else {
            self.blocks.insert(index, ActiveBlock::Other);
            return Ok(());
        };
        let kind = block.kind.as_deref().unwrap_or("");

        match kind {
            "text" => {
                self.blocks.insert(index, ActiveBlock::Text);
                if let Some(initial) = block.text
                    && !initial.is_empty()
                {
                    out.push(ModelStreamEvent::TextDelta(initial));
                }
            }
            "thinking" => {
                self.blocks.insert(index, ActiveBlock::Thinking);
                if let Some(initial) = block.thinking
                    && !initial.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingDelta(initial));
                }
            }
            "redacted_thinking" => {
                self.blocks.insert(index, ActiveBlock::Other);
                out.push(ModelStreamEvent::RedactedThinking);
                if let Some(sig) = block.data
                    && !sig.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingSignature(sig));
                }
            }
            "tool_use" => {
                let raw_id = block.id.as_deref().unwrap_or("");
                let call_id =
                    ToolCallId::new(raw_id).map_err(|err| ProviderError::StreamCorrupted {
                        message: format!("missing or invalid tool_use id: {err}"),
                    })?;
                let name = block.name.unwrap_or_default();
                self.blocks
                    .insert(index, ActiveBlock::ToolUse(call_id.clone()));
                out.push(ModelStreamEvent::ToolCallStart { id: call_id, name });
            }
            _ => {
                self.blocks.insert(index, ActiveBlock::Other);
            }
        }

        Ok(())
    }

    fn handle_block_delta(
        &self,
        raw_index: Option<u64>,
        delta: Option<AnthropicDelta<'_>>,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let Some(delta) = delta else {
            return Ok(());
        };
        let index = usize::try_from(raw_index.unwrap_or(0)).unwrap_or(0);
        let kind = delta.kind.as_deref().unwrap_or("");

        match kind {
            "text_delta" => {
                if let Some(text) = delta.text
                    && !text.is_empty()
                {
                    out.push(ModelStreamEvent::TextDelta(text));
                }
                Ok(())
            }
            "thinking_delta" => {
                if let Some(thinking) = delta.thinking
                    && !thinking.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingDelta(thinking));
                }
                Ok(())
            }
            "signature_delta" => {
                if let Some(sig) = delta.signature
                    && !sig.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingSignature(sig));
                }
                Ok(())
            }
            "input_json_delta" => {
                let Some(ActiveBlock::ToolUse(call_id)) = self.blocks.get(&index) else {
                    return Err(ProviderError::StreamCorrupted {
                        message: format!("received input_json_delta for non-tool block {index}"),
                    });
                };
                if let Some(partial) = delta.partial_json
                    && !partial.is_empty()
                {
                    out.push(ModelStreamEvent::ToolCallArgsDelta {
                        id: call_id.clone(),
                        delta: partial,
                    });
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn handle_block_stop(&mut self, raw_index: Option<u64>, out: &mut Vec<ModelStreamEvent>) {
        let index = usize::try_from(raw_index.unwrap_or(0)).unwrap_or(0);
        if let Some(ActiveBlock::ToolUse(id)) = self.blocks.remove(&index) {
            out.push(ModelStreamEvent::ToolCallEnd { id });
        }
    }

    fn handle_message_delta(
        &mut self,
        delta: Option<&AnthropicDelta<'_>>,
        usage: Option<AnthropicUsage>,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        if let Some(reason_str) = delta
            .and_then(|d| d.stop_reason.as_deref())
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

        if let Some(usage_obj) = usage {
            let cumulative_output = usage_obj.output.unwrap_or(0);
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
        Ok(())
    }

    fn handle_message_start(
        &mut self,
        message: Option<AnthropicMessageStart>,
        out: &mut Vec<ModelStreamEvent>,
    ) {
        let Some(usage) = message.and_then(|m| m.usage.0) else {
            return;
        };
        let initial_output = usage.output.unwrap_or(0);
        self.emitted_output_tokens = self.emitted_output_tokens.max(initial_output);
        let parsed = TokenUsage {
            input_tokens: usage.input.unwrap_or(0),
            output_tokens: initial_output,
            cache_read_tokens: usage.cache_read.unwrap_or(0),
            cache_write_tokens: usage.cache_creation.unwrap_or(0),
        };
        out.push(ModelStreamEvent::Usage(parsed));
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

fn parse_stream_error(mut error: Option<AnthropicErrorObj<'_>>) -> ProviderError {
    let message = error
        .as_mut()
        .and_then(|e| e.message.take())
        .unwrap_or_else(|| "Anthropic stream error".to_owned());
    let err_type = error
        .as_ref()
        .and_then(|e| e.err_type.as_deref())
        .unwrap_or("api_error");
    let err_code = error
        .as_ref()
        .and_then(|e| e.code.as_ref().and_then(LenientErrorCode::as_str))
        .unwrap_or("");
    let status = error
        .as_ref()
        .and_then(|e| e.status)
        .and_then(|v| u16::try_from(v).ok());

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

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn non_object_sse_payload_still_dispatches_error_and_message_stop() {
        let mut parser = AnthropicSseParser::default();
        assert!(parser.feed("error", "\"overloaded\"").is_err());
        assert!(parser.feed("error", "null").is_err());

        let events = parser.feed("message_stop", "null").unwrap();
        assert_eq!(
            events,
            vec![ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }]
        );
    }
}
