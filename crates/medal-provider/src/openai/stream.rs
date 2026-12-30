use std::collections::BTreeMap;

use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use serde_json::Value;

use crate::http::classify_stream_error;

#[derive(Debug, Clone)]
struct OpenAiToolCallSlot {
    id: ToolCallId,
    name: String,
    args_buf: String,
    started: bool,
}

#[derive(Debug)]
pub(crate) struct OpenAiSseParser {
    synthetic_prefix: String,
    call_order: Vec<ToolCallId>,
    calls_by_id: BTreeMap<ToolCallId, OpenAiToolCallSlot>,
    active_by_index: BTreeMap<usize, ToolCallId>,
    last_active_call: Option<ToolCallId>,
    finish_reason: Option<StopReason>,
    done_emitted: bool,
}

impl Default for OpenAiSseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAiSseParser {
    pub(crate) fn new() -> Self {
        Self {
            synthetic_prefix: format!("{:016x}", fastrand::u64(..)),
            call_order: Vec::new(),
            calls_by_id: BTreeMap::new(),
            active_by_index: BTreeMap::new(),
            last_active_call: None,
            finish_reason: None,
            done_emitted: false,
        }
    }

    pub(crate) fn feed(&mut self, data: &str) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        if trimmed == "[DONE]" {
            return Ok(self.flush_done());
        }

        let chunk: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid OpenAI SSE JSON chunk: {err}"),
            })?;

        if let Some(err_obj) = chunk.get("error").filter(|v| !v.is_null()) {
            let err_type = err_obj["type"].as_str().unwrap_or("");
            let err_code = err_obj["code"].as_str().unwrap_or("");
            let status = err_obj["code"]
                .as_u64()
                .or_else(|| err_obj["status"].as_u64())
                .and_then(|v| u16::try_from(v).ok());
            let msg = err_obj["message"]
                .as_str()
                .unwrap_or("OpenAI stream error")
                .to_owned();
            return Err(classify_stream_error(err_type, err_code, status, msg));
        }

        let mut out = Vec::new();

        if let Some(choice) = chunk["choices"].as_array().and_then(|arr| arr.first()) {
            self.extract_choice_events(choice, &mut out)?;
        }

        if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
            let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
            let output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
            let cached_tokens = usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
            // 设计意图：OpenAI 的 prompt_tokens 已包含 cached_tokens，必须减去以避免 total_input_tokens 双倍计费。
            out.push(ModelStreamEvent::Usage(TokenUsage {
                input_tokens: prompt_tokens.saturating_sub(cached_tokens),
                output_tokens,
                cache_read_tokens: cached_tokens,
                cache_write_tokens: 0,
            }));
        }

        Ok(out)
    }

    fn extract_choice_events(
        &mut self,
        choice: &Value,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let delta = &choice["delta"];

        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            out.push(ModelStreamEvent::ThinkingDelta(reasoning.to_owned()));
        }

        if let Some(text) = delta["content"].as_str()
            && !text.is_empty()
        {
            out.push(ModelStreamEvent::TextDelta(text.to_owned()));
        }

        if let Some(tool_calls) = delta["tool_calls"].as_array() {
            for tc in tool_calls {
                self.extract_tool_call_delta(tc, out)?;
            }
        }

        if let Some(reason) = choice["finish_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.finish_reason = Some(map_finish_reason(reason));
        }

        Ok(())
    }

    fn resolve_tool_call_id(&mut self, tc: &Value) -> Result<ToolCallId, ProviderError> {
        let wire_idx = tc["index"].as_u64().and_then(|i| usize::try_from(i).ok());
        let raw_id = tc["id"].as_str().map(str::trim).filter(|s| !s.is_empty());

        // 优先按显式 `id` 分槽（解决兼容网关省略 `index` 或并行调用重复返回 `index: 0` 导致的串槽覆盖），
        // 续片无 `id` 时回退到 `active_by_index[idx]` 或 `last_active_call`。
        let call_id = if let Some(id_str) = raw_id {
            let parsed_id =
                ToolCallId::new(id_str).map_err(|err| ProviderError::StreamCorrupted {
                    message: format!("invalid tool_call id: {err}"),
                })?;
            self.ensure_tool_call_slot(&parsed_id);
            parsed_id
        } else if let Some(existing) = wire_idx
            .and_then(|idx| self.active_by_index.get(&idx))
            .cloned()
        {
            existing
        } else if wire_idx.is_none()
            && let Some(existing) = self.last_active_call.clone()
        {
            existing
        } else {
            let synth_idx = wire_idx.unwrap_or(self.call_order.len());
            let synth_id = ToolCallId::new(format!("call_{}_{synth_idx}", self.synthetic_prefix))
                .map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid synthetic tool_call id: {err}"),
            })?;
            self.ensure_tool_call_slot(&synth_id);
            synth_id
        };

        if let Some(idx) = wire_idx {
            self.active_by_index.insert(idx, call_id.clone());
        }
        self.last_active_call = Some(call_id.clone());
        Ok(call_id)
    }

    fn ensure_tool_call_slot(&mut self, id: &ToolCallId) {
        if !self.calls_by_id.contains_key(id) {
            self.call_order.push(id.clone());
            self.calls_by_id.insert(
                id.clone(),
                OpenAiToolCallSlot {
                    id: id.clone(),
                    name: String::new(),
                    args_buf: String::new(),
                    started: false,
                },
            );
        }
    }

    fn extract_tool_call_delta(
        &mut self,
        tc: &Value,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let call_id = self.resolve_tool_call_id(tc)?;
        let name_chunk = tc["function"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let args_chunk = tc["function"]["arguments"]
            .as_str()
            .filter(|s| !s.is_empty());

        if let Some(slot) = self.calls_by_id.get_mut(&call_id) {
            if slot.name.is_empty()
                && let Some(name) = name_chunk
            {
                name.clone_into(&mut slot.name);
                if slot.started {
                    // `function.name` 在后续分片才到达：补发一次 `ToolCallStart` 供上层补全工具名。
                    out.push(ModelStreamEvent::ToolCallStart {
                        id: slot.id.clone(),
                        name: slot.name.clone(),
                    });
                }
            }

            if !slot.started && (!slot.name.is_empty() || args_chunk.is_some()) {
                slot.started = true;
                out.push(ModelStreamEvent::ToolCallStart {
                    id: slot.id.clone(),
                    name: slot.name.clone(),
                });
            }

            if let Some(args_delta) = args_chunk {
                slot.args_buf.push_str(args_delta);
                out.push(ModelStreamEvent::ToolCallArgsDelta {
                    id: slot.id.clone(),
                    delta: args_delta.to_owned(),
                });
            }
        }
        Ok(())
    }

    /// 流正常 EOF 时：仅当服务端已明确回报 `finish_reason` 却省略 `data: [DONE]` 才补发收尾事件；
    /// 若中途断流（`finish_reason` 为 `None`），则不补发 `Done`，使上层按异常截断报错。
    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted || self.finish_reason.is_none() {
            return Vec::new();
        }
        self.flush_done()
    }

    fn flush_done(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        let had_tool_calls = !self.calls_by_id.is_empty();
        self.active_by_index.clear();
        self.last_active_call = None;

        // 部分 OpenAI 兼容网关在流式返回 tool_calls 时误报 finish_reason="stop"，自动修正为 ToolUse。
        let stop_reason = match (self.finish_reason, had_tool_calls) {
            (None | Some(StopReason::EndTurn), true) => StopReason::ToolUse,
            (Some(reason), _) => reason,
            (None, false) => StopReason::EndTurn,
        };

        let mut out = Vec::new();
        if stop_reason == StopReason::MaxTokens {
            // `finish_reason == "length"` 触发输出截断时，仅为参数已构成完整 JSON 对象的调用
            // 补发 `ToolCallEnd`；截断/非法 JSON 调用保留未闭合状态，使上层
            // `StreamAccumulator::drop_incomplete_tool_calls()` 精准丢弃截断调用而非误伤同轮完整并行调用。
            for id in std::mem::take(&mut self.call_order) {
                if let Some(slot) = self.calls_by_id.remove(&id)
                    && serde_json::from_str::<Value>(&slot.args_buf).is_ok_and(|v| v.is_object())
                {
                    if !slot.started {
                        out.push(ModelStreamEvent::ToolCallStart {
                            id: slot.id.clone(),
                            name: slot.name,
                        });
                    }
                    out.push(ModelStreamEvent::ToolCallEnd { id: slot.id });
                }
            }
        } else {
            for id in std::mem::take(&mut self.call_order) {
                if let Some(slot) = self.calls_by_id.remove(&id) {
                    if !slot.started {
                        out.push(ModelStreamEvent::ToolCallStart {
                            id: slot.id.clone(),
                            name: slot.name,
                        });
                    }
                    out.push(ModelStreamEvent::ToolCallEnd { id: slot.id });
                }
            }
        }
        out.push(ModelStreamEvent::Done { stop_reason });
        out
    }
}

fn map_finish_reason(raw: &str) -> StopReason {
    match raw {
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        _ => StopReason::EndTurn,
    }
}
