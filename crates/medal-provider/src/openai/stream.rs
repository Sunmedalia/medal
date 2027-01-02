use std::collections::BTreeMap;
use std::fmt;

use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use serde::Deserialize;
use serde_json::Value;

use crate::http::{
    LenientCowStr, LenientErrorCode, LenientMap, LenientSeq, classify_stream_error,
    deserialize_opt_string_lenient, deserialize_opt_u64_lenient,
};

#[derive(Debug, Clone)]
struct OpenAiToolCallSlot {
    id: ToolCallId,
    name: String,
    args_buf: String,
    started: bool,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiSseChunk<'a> {
    #[serde(default, borrow)]
    error: Option<OpenAiStreamError<'a>>,
    #[serde(default, borrow)]
    choices: FirstChoiceOnly<'a>,
    #[serde(default)]
    usage: LenientMap<OpenAiUsage>,
}

/// 兼容 `error` 为 JSON 对象或任意非 null 值的零 DOM 包装器。
#[derive(Debug)]
enum OpenAiStreamError<'a> {
    Object(OpenAiErrorObj<'a>),
    NonObject,
}

impl<'de: 'a, 'a> Deserialize<'de> for OpenAiStreamError<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ErrorVisitor;

        impl<'de> serde::de::Visitor<'de> for ErrorVisitor {
            type Value = OpenAiStreamError<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("OpenAI error object or value")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                OpenAiErrorObj::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(OpenAiStreamError::Object)
            }

            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(OpenAiStreamError::NonObject)
            }

            fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(OpenAiStreamError::NonObject)
            }

            fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(OpenAiStreamError::NonObject)
            }

            fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(OpenAiStreamError::NonObject)
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(OpenAiStreamError::NonObject)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(OpenAiStreamError::NonObject)
            }
        }

        deserializer.deserialize_any(ErrorVisitor)
    }
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiErrorObj<'a> {
    #[serde(rename = "type", default, borrow)]
    err_type: LenientCowStr<'a>,
    #[serde(default, borrow)]
    code: Option<LenientErrorCode<'a>>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    status: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    message: Option<String>,
}

/// 零 `Vec` 分配提取 `choices[0]`，其余元素零分配跳过（等价于 `choices.as_array()?.first()`）。
#[derive(Debug, Default)]
struct FirstChoiceOnly<'a>(Option<OpenAiChoice<'a>>);

impl<'de: 'a, 'a> Deserialize<'de> for FirstChoiceOnly<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ChoiceSeqVisitor;

        impl<'de> serde::de::Visitor<'de> for ChoiceSeqVisitor {
            type Value = FirstChoiceOnly<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("choices array or ignored non-array value")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let first = seq.next_element::<LenientMap<OpenAiChoice<'de>>>()?;
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FirstChoiceOnly(first.and_then(|m| m.0)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(FirstChoiceOnly(None))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(FirstChoiceOnly(None))
            }
        }

        deserializer.deserialize_any(ChoiceSeqVisitor)
    }
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiChoice<'a> {
    #[serde(default, borrow)]
    delta: LenientMap<OpenAiDelta<'a>>,
    #[serde(default, borrow)]
    finish_reason: LenientCowStr<'a>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiDelta<'a> {
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    content: Option<String>,
    #[serde(default, borrow)]
    tool_calls: LenientSeq<LenientMap<OpenAiToolCallDelta<'a>>>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiToolCallDelta<'a> {
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    index: Option<u64>,
    #[serde(default, borrow)]
    id: LenientCowStr<'a>,
    #[serde(default, borrow)]
    function: LenientMap<OpenAiFunctionDelta<'a>>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiFunctionDelta<'a> {
    #[serde(default, borrow)]
    name: LenientCowStr<'a>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
    arguments: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiUsage {
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: LenientMap<OpenAiPromptTokensDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiPromptTokensDetails {
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    cached_tokens: Option<u64>,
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
        let mut out = Vec::new();
        self.feed_into(data, &mut out)?;
        Ok(out)
    }

    pub(crate) fn feed_into(
        &mut self,
        data: &str,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }

        if trimmed == "[DONE]" {
            self.flush_done_into(out);
            return Ok(());
        }

        let LenientMap(Some(chunk)): LenientMap<OpenAiSseChunk<'_>> = serde_json::from_str(trimmed)
            .map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid OpenAI SSE JSON chunk: {err}"),
            })?
        else {
            return Ok(());
        };

        if let Some(err_val) = chunk.error {
            let (err_type, err_code, status, msg) = match err_val {
                OpenAiStreamError::Object(err_obj) => {
                    let err_type = err_obj.err_type.as_deref().unwrap_or("").to_owned();
                    let err_code = err_obj
                        .code
                        .as_ref()
                        .and_then(LenientErrorCode::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let status = err_obj
                        .code
                        .as_ref()
                        .and_then(LenientErrorCode::as_u64)
                        .or(err_obj.status)
                        .and_then(|v| u16::try_from(v).ok());
                    let msg = err_obj
                        .message
                        .unwrap_or_else(|| "OpenAI stream error".to_owned());
                    (err_type, err_code, status, msg)
                }
                OpenAiStreamError::NonObject => (
                    String::new(),
                    String::new(),
                    None,
                    "OpenAI stream error".to_owned(),
                ),
            };
            return Err(classify_stream_error(&err_type, &err_code, status, msg));
        }

        if let Some(choice) = chunk.choices.0 {
            self.extract_choice_events(choice, out)?;
        }

        if let Some(usage) = chunk.usage.0 {
            let prompt_tokens = usage.prompt_tokens.unwrap_or(0);
            let output_tokens = usage.completion_tokens.unwrap_or(0);
            let cached_tokens = usage
                .prompt_tokens_details
                .0
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0);
            // 设计意图：OpenAI 的 prompt_tokens 已包含 cached_tokens，必须减去以避免 total_input_tokens 双倍计费。
            out.push(ModelStreamEvent::Usage(TokenUsage {
                input_tokens: prompt_tokens.saturating_sub(cached_tokens),
                output_tokens,
                cache_read_tokens: cached_tokens,
                cache_write_tokens: 0,
            }));
        }

        Ok(())
    }

    fn extract_choice_events(
        &mut self,
        choice: OpenAiChoice<'_>,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        if let Some(delta) = choice.delta.0 {
            let reasoning = delta.reasoning_content.or(delta.reasoning);
            if let Some(reasoning) = reasoning
                && !reasoning.is_empty()
            {
                out.push(ModelStreamEvent::ThinkingDelta(reasoning));
            }

            if let Some(text) = delta.content
                && !text.is_empty()
            {
                out.push(ModelStreamEvent::TextDelta(text));
            }

            if let Some(tool_calls) = delta.tool_calls.0 {
                for LenientMap(tc) in tool_calls {
                    self.extract_tool_call_delta(tc.unwrap_or_default(), out)?;
                }
            }
        }

        if let Some(reason) = choice
            .finish_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.finish_reason = Some(map_finish_reason(reason));
        }

        Ok(())
    }

    fn resolve_tool_call_id(
        &mut self,
        raw_index: Option<u64>,
        raw_id_str: Option<&str>,
    ) -> Result<ToolCallId, ProviderError> {
        let wire_idx = raw_index.and_then(|i| usize::try_from(i).ok());
        let raw_id = raw_id_str.map(str::trim).filter(|s| !s.is_empty());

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
        tc: OpenAiToolCallDelta<'_>,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let call_id = self.resolve_tool_call_id(tc.index, tc.id.as_deref())?;
        let mut func = tc.function.0;
        let args_chunk = func
            .as_mut()
            .and_then(|f| f.arguments.take())
            .filter(|s| !s.is_empty());
        let name_chunk = func
            .as_ref()
            .and_then(|f| f.name.as_deref())
            .map(str::trim)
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
                slot.args_buf.push_str(&args_delta);
                out.push(ModelStreamEvent::ToolCallArgsDelta {
                    id: slot.id.clone(),
                    delta: args_delta,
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
        let mut out = Vec::new();
        self.flush_done_into(&mut out);
        out
    }

    fn flush_done_into(&mut self, out: &mut Vec<ModelStreamEvent>) {
        if self.done_emitted {
            return;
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
