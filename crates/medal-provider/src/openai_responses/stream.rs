use std::collections::{BTreeMap, BTreeSet};

use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use serde_json::Value;

use crate::http::{classify_stream_error, looks_like_context_overflow};

#[derive(Debug, Clone)]
struct ResponsesToolCallState {
    id: ToolCallId,
    name: String,
    emitted_args: String,
    started: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenItemRef {
    item_id: Option<String>,
    output_index: Option<usize>,
    call_id: Option<ToolCallId>,
}

impl OpenItemRef {
    fn matches(
        &self,
        item_id: Option<&str>,
        output_index: Option<usize>,
        call_id: Option<&ToolCallId>,
    ) -> bool {
        (item_id.is_some() && self.item_id.as_deref() == item_id)
            || (output_index.is_some() && self.output_index == output_index)
            || (call_id.is_some() && self.call_id.as_ref() == call_id)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ResponsesStreamPhase {
    #[default]
    Streaming,
    /// 至少一个非推理 `output_item.done` 已完成且无挂起未完结项/文本，EOF 时可安全补发收尾 `Done`。
    CompletableOnEof,
    /// 已收到显式 `[DONE]` 哨兵帧，EOF 时可直接收尾 `Done`。
    DoneMarkerReceived,
    DoneEmitted,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ResponsesStopHint {
    #[default]
    EndTurn,
    ToolUse,
    Refusal,
}

impl ResponsesStopHint {
    const fn to_stop_reason(self) -> StopReason {
        match self {
            Self::EndTurn => StopReason::EndTurn,
            Self::ToolUse => StopReason::ToolUse,
            Self::Refusal => StopReason::Refusal,
        }
    }
}

/// OpenAI Responses API 语义化 SSE 状态机。
#[derive(Debug, Default)]
pub(crate) struct OpenAiResponsesSseParser {
    calls_by_id: BTreeMap<ToolCallId, ResponsesToolCallState>,
    calls_by_item_id: BTreeMap<String, ToolCallId>,
    calls_by_index: BTreeMap<usize, ToolCallId>,
    open_items: Vec<OpenItemRef>,
    phase: ResponsesStreamPhase,
    stop_hint: ResponsesStopHint,
    saw_completed_non_reasoning_item: bool,
    has_open_text: bool,
    has_open_reasoning_text: bool,
}

impl OpenAiResponsesSseParser {
    fn mark_streaming_active(&mut self) {
        if self.phase == ResponsesStreamPhase::CompletableOnEof {
            self.phase = ResponsesStreamPhase::Streaming;
        }
    }

    fn note_tool_call(&mut self) {
        if self.stop_hint == ResponsesStopHint::EndTurn {
            self.stop_hint = ResponsesStopHint::ToolUse;
        }
    }

    fn note_refusal(&mut self) {
        self.stop_hint = ResponsesStopHint::Refusal;
    }

    fn has_open_items_or_text(&self) -> bool {
        self.has_open_text
            || self.has_open_reasoning_text
            || !self.open_items.is_empty()
            || !self.calls_by_id.is_empty()
    }

    pub(crate) fn feed(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            if self.phase != ResponsesStreamPhase::DoneEmitted {
                self.phase = ResponsesStreamPhase::DoneMarkerReceived;
            }
            return Ok(Vec::new());
        }

        let payload: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid OpenAI Responses SSE JSON on '{event_name}': {err}"),
            })?;

        // 兼容省略 `event:` 行或统一使用 `event: message` 的网关/代理：回退读取 `payload["type"]`。
        let kind = if event_name.is_empty() || event_name == "message" {
            payload["type"].as_str().unwrap_or("")
        } else {
            event_name
        };

        match kind {
            "response.output_item.added" => self.handle_output_item_added(&payload),
            "response.output_text.delta" => {
                let evts = extract_delta(&payload, ModelStreamEvent::TextDelta);
                if !evts.is_empty() {
                    self.has_open_text = true;
                    self.mark_streaming_active();
                }
                Ok(evts)
            }
            "response.output_text.done" | "response.refusal.done" => {
                self.has_open_text = false;
                Ok(Vec::new())
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let evts = extract_delta(&payload, ModelStreamEvent::ThinkingDelta);
                if !evts.is_empty() {
                    self.has_open_reasoning_text = true;
                    self.mark_streaming_active();
                }
                Ok(evts)
            }
            "response.refusal.delta" => {
                self.note_refusal();
                let evts = extract_delta(&payload, ModelStreamEvent::TextDelta);
                if !evts.is_empty() {
                    self.has_open_text = true;
                    self.mark_streaming_active();
                }
                Ok(evts)
            }
            "response.function_call_arguments.delta" => {
                self.mark_streaming_active();
                self.handle_func_args_delta(&payload)
            }
            "response.function_call_arguments.done" => Ok(self.handle_func_args_done(&payload)),
            "response.output_item.done" => self.handle_output_item_done(&payload),
            "response.completed" | "response.done" => Ok(self.handle_completed(&payload)),
            "response.incomplete" => self.handle_incomplete(&payload),
            "response.failed" | "error" => Err(parse_responses_error(&payload)),
            _ => Ok(Vec::new()),
        }
    }

    /// 流正常 EOF 兜底：仅当收到 `[DONE]`，或至少一个非推理输出项已完成且无任何挂起未完结项/文本时
    /// 才补发收尾 `Done`；若仅推理完成或中途断流则绝不伪造成功。
    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        let can_complete = match self.phase {
            ResponsesStreamPhase::DoneMarkerReceived => true,
            ResponsesStreamPhase::CompletableOnEof => {
                self.saw_completed_non_reasoning_item && !self.has_open_items_or_text()
            }
            ResponsesStreamPhase::Streaming | ResponsesStreamPhase::DoneEmitted => false,
        };
        if !can_complete {
            return Vec::new();
        }
        self.phase = ResponsesStreamPhase::DoneEmitted;
        let mut out = Vec::new();
        self.flush_open_tool_calls(&mut out);
        out.push(ModelStreamEvent::Done {
            stop_reason: self.stop_hint.to_stop_reason(),
        });
        out
    }

    fn lookup_call_id(&self, payload: &Value) -> Option<ToolCallId> {
        let by_item = payload["item_id"]
            .as_str()
            .and_then(|id| self.calls_by_item_id.get(id));
        let by_idx = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|idx| self.calls_by_index.get(&idx));
        by_item.or(by_idx).cloned()
    }

    fn append_missing_args(
        slot: &mut ResponsesToolCallState,
        final_args: &str,
        out: &mut Vec<ModelStreamEvent>,
    ) {
        if final_args.is_empty() {
            return;
        }
        if slot.emitted_args.is_empty() {
            final_args.clone_into(&mut slot.emitted_args);
            out.push(ModelStreamEvent::ToolCallArgsDelta {
                id: slot.id.clone(),
                delta: final_args.to_owned(),
            });
        } else if let Some(suffix) = final_args.strip_prefix(&slot.emitted_args)
            && !suffix.is_empty()
        {
            final_args.clone_into(&mut slot.emitted_args);
            out.push(ModelStreamEvent::ToolCallArgsDelta {
                id: slot.id.clone(),
                delta: suffix.to_owned(),
            });
        }
    }

    fn handle_output_item_added(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        self.mark_streaming_active();
        let item = &payload["item"];
        let item_id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let output_index = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok());
        let call_id_opt = item["call_id"]
            .as_str()
            .and_then(|cid| ToolCallId::new(cid).ok());
        if item_id.is_some() || output_index.is_some() || call_id_opt.is_some() {
            let item_ref = OpenItemRef {
                item_id: item_id.clone(),
                output_index,
                call_id: call_id_opt,
            };
            if !self.open_items.iter().any(|existing| {
                existing.matches(
                    item_ref.item_id.as_deref(),
                    item_ref.output_index,
                    item_ref.call_id.as_ref(),
                )
            }) {
                self.open_items.push(item_ref);
            }
        }

        if item["type"].as_str() != Some("function_call") {
            return Ok(Vec::new());
        }

        let raw_call_id = item["call_id"]
            .as_str()
            .or_else(|| item["id"].as_str())
            .unwrap_or("");
        let call_id =
            ToolCallId::new(raw_call_id).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("missing or invalid Responses function_call id: {err}"),
            })?;
        let name = item["name"].as_str().unwrap_or("").to_owned();

        if let Some(ref id_str) = item_id {
            self.calls_by_item_id
                .insert(id_str.clone(), call_id.clone());
        }
        if let Some(idx) = output_index {
            self.calls_by_index.insert(idx, call_id.clone());
        }

        self.note_tool_call();
        let mut out = vec![ModelStreamEvent::ToolCallStart {
            id: call_id.clone(),
            name: name.clone(),
        }];
        let mut state = ResponsesToolCallState {
            id: call_id.clone(),
            name,
            emitted_args: String::new(),
            started: true,
        };
        if let Some(initial_args) = item["arguments"].as_str()
            && !initial_args.is_empty()
        {
            Self::append_missing_args(&mut state, initial_args, &mut out);
        }
        self.calls_by_id.insert(call_id, state);
        Ok(out)
    }

    fn handle_func_args_delta(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let delta = payload["delta"].as_str().unwrap_or("");
        if delta.is_empty() {
            return Ok(Vec::new());
        }

        let Some(call_id) = self.lookup_call_id(payload) else {
            return Err(ProviderError::StreamCorrupted {
                message: "received function_call_arguments.delta for unknown tool item".to_owned(),
            });
        };

        if let Some(slot) = self.calls_by_id.get_mut(&call_id) {
            slot.emitted_args.push_str(delta);
        }

        Ok(vec![ModelStreamEvent::ToolCallArgsDelta {
            id: call_id,
            delta: delta.to_owned(),
        }])
    }

    fn handle_func_args_done(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let final_args = payload["arguments"].as_str().unwrap_or("");
        if final_args.is_empty() {
            return Vec::new();
        }
        let Some(call_id) = self.lookup_call_id(payload) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(slot) = self.calls_by_id.get_mut(&call_id) {
            Self::append_missing_args(slot, final_args, &mut out);
        }
        out
    }

    fn handle_output_item_done(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let item = &payload["item"];
        let item_type = item["type"].as_str().unwrap_or("");
        let item_incomplete = item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s != "completed");
        let done_item_id = item["id"].as_str().filter(|s| !s.is_empty());
        let done_output_idx = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok());
        let done_call_id = item["call_id"]
            .as_str()
            .and_then(|cid| ToolCallId::new(cid).ok());
        if !item_incomplete
            && let Some(pos) = self.open_items.iter().position(|entry| {
                entry.matches(done_item_id, done_output_idx, done_call_id.as_ref())
            })
        {
            self.open_items.remove(pos);
        }

        let events = match item_type {
            "function_call" => {
                self.handle_function_call_done(item, done_item_id, done_output_idx, done_call_id)?
            }
            "reasoning" => self.handle_reasoning_done(item),
            "message" => {
                if !item_incomplete {
                    self.has_open_text = false;
                    self.saw_completed_non_reasoning_item = true;
                }
                if let Some(parts) = item["content"].as_array()
                    && parts.iter().any(|p| p["type"].as_str() == Some("refusal"))
                {
                    self.note_refusal();
                }
                Vec::new()
            }
            other => {
                if !other.is_empty() && !item_incomplete {
                    self.saw_completed_non_reasoning_item = true;
                }
                Vec::new()
            }
        };

        // 绝不因单个 reasoning 项或未完成项结束就进入 CompletableOnEof；仅当非推理输出项完成且零挂起项/文本时才允许 EOF 收尾。
        if !item_incomplete
            && self.phase == ResponsesStreamPhase::Streaming
            && item_type != "reasoning"
            && self.saw_completed_non_reasoning_item
            && !self.has_open_items_or_text()
        {
            self.phase = ResponsesStreamPhase::CompletableOnEof;
        }
        Ok(events)
    }

    fn handle_function_call_done(
        &mut self,
        item: &Value,
        done_item_id: Option<&str>,
        done_output_idx: Option<usize>,
        done_call_id: Option<ToolCallId>,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        if item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s != "completed")
        {
            // 未完成的 function_call（如 status == "incomplete"）保持挂起、不发射 ToolCallEnd，
            // 也不进入 CompletableOnEof，让上层在 MaxTokens 时干净丢弃且早 EOF 不伪造 Done。
            return Ok(Vec::new());
        }

        self.note_tool_call();
        self.saw_completed_non_reasoning_item = true;
        let from_item = done_item_id.and_then(|id| self.calls_by_item_id.remove(id));
        let from_idx = done_output_idx.and_then(|idx| self.calls_by_index.remove(&idx));
        let from_call_id = done_call_id.filter(|cid| self.calls_by_id.contains_key(cid));
        let existing_id = from_item.or(from_idx).or(from_call_id);

        let mut out = Vec::new();
        let mut slot = if let Some(id) = existing_id
            && let Some(st) = self.calls_by_id.remove(&id)
        {
            st
        } else {
            // 兼容部分网关跳过 output_item.added 直接在 output_item.done 返回完整 function_call
            let raw_id = item["call_id"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .unwrap_or("");
            let id = ToolCallId::new(raw_id).map_err(|err| ProviderError::StreamCorrupted {
                message: format!(
                    "missing or invalid Responses function_call id in output_item.done: {err}"
                ),
            })?;
            let name = item["name"].as_str().unwrap_or("").to_owned();
            out.push(ModelStreamEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
            });
            ResponsesToolCallState {
                id,
                name,
                emitted_args: String::new(),
                started: true,
            }
        };

        // 清理 calls_by_item_id / calls_by_index 中所有指向该 slot.id 的残留映射，
        // 防止部分字段缺失时在 flush_open_tool_calls 阶段重复发射 ToolCallEnd。
        self.calls_by_item_id.retain(|_, v| *v != slot.id);
        self.calls_by_index.retain(|_, v| *v != slot.id);

        if slot.name.is_empty()
            && let Some(name) = item["name"].as_str().filter(|s| !s.is_empty())
        {
            name.clone_into(&mut slot.name);
            out.push(ModelStreamEvent::ToolCallStart {
                id: slot.id.clone(),
                name: slot.name.clone(),
            });
        } else if !slot.started {
            slot.started = true;
            out.push(ModelStreamEvent::ToolCallStart {
                id: slot.id.clone(),
                name: slot.name.clone(),
            });
        }

        if let Some(final_args) = item["arguments"].as_str() {
            Self::append_missing_args(&mut slot, final_args, &mut out);
        }

        out.push(ModelStreamEvent::ToolCallEnd { id: slot.id });
        Ok(out)
    }

    fn handle_reasoning_done(&mut self, item: &Value) -> Vec<ModelStreamEvent> {
        let had_text = std::mem::replace(&mut self.has_open_reasoning_text, false);
        let fallback_summary = if had_text {
            String::new()
        } else {
            extract_reasoning_summary_text(item)
        };
        let enc = item["encrypted_content"].as_str().filter(|s| !s.is_empty());

        let mut out = Vec::new();
        if let Some(enc_blob) = enc {
            if had_text {
                out.push(ModelStreamEvent::ThinkingSignature(enc_blob.to_owned()));
            } else if !fallback_summary.is_empty() {
                // ThinkingDelta 会驱动 StreamAccumulator 先落盘前一个带签名的思考块，防止多段签名拼接损坏
                out.push(ModelStreamEvent::ThinkingDelta(fallback_summary));
                out.push(ModelStreamEvent::ThinkingSignature(enc_blob.to_owned()));
            } else {
                // 无摘要文本的加密推理块先发 RedactedThinking 强制切分块边界，避免多段 encrypted_content 串接
                out.push(ModelStreamEvent::RedactedThinking);
                out.push(ModelStreamEvent::ThinkingSignature(enc_blob.to_owned()));
            }
        } else if !had_text && !fallback_summary.is_empty() {
            out.push(ModelStreamEvent::ThinkingDelta(fallback_summary));
        }
        out
    }

    fn handle_completed(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        if self.phase == ResponsesStreamPhase::DoneEmitted {
            return Vec::new();
        }
        self.phase = ResponsesStreamPhase::DoneEmitted;

        let mut out = Vec::new();
        let usage_val = &payload["response"]["usage"];
        if let Some(usage) = extract_responses_usage(usage_val) {
            out.push(ModelStreamEvent::Usage(usage));
        }

        self.flush_open_tool_calls(&mut out);

        out.push(ModelStreamEvent::Done {
            stop_reason: self.stop_hint.to_stop_reason(),
        });
        out
    }

    fn handle_incomplete(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let reason = payload["response"]["incomplete_details"]["reason"]
            .as_str()
            .unwrap_or("");
        if looks_like_context_overflow(reason) {
            return Err(ProviderError::ContextOverflow {
                prompt_tokens: None,
                limit: None,
                message: format!("OpenAI Responses incomplete due to '{reason}'"),
            });
        }

        if self.phase == ResponsesStreamPhase::DoneEmitted {
            return Ok(Vec::new());
        }
        self.phase = ResponsesStreamPhase::DoneEmitted;

        let mut out = Vec::new();
        if let Some(usage) = extract_responses_usage(&payload["response"]["usage"]) {
            out.push(ModelStreamEvent::Usage(usage));
        }

        let stop_reason =
            if reason == "content_filter" || self.stop_hint == ResponsesStopHint::Refusal {
                StopReason::Refusal
            } else {
                StopReason::MaxTokens
            };
        if stop_reason == StopReason::MaxTokens {
            // `MaxTokens` 截断时保留未闭合工具调用（不补发 `ToolCallEnd`），
            // 由上层 `StreamAccumulator::drop_incomplete_tool_calls()` 丢弃半截工具调用。
            self.calls_by_index.clear();
            self.calls_by_item_id.clear();
            self.calls_by_id.clear();
        } else {
            self.flush_open_tool_calls(&mut out);
        }

        out.push(ModelStreamEvent::Done { stop_reason });
        Ok(out)
    }

    fn flush_open_tool_calls(&mut self, out: &mut Vec<ModelStreamEvent>) {
        let mut seen = BTreeSet::new();
        for id in std::mem::take(&mut self.calls_by_index)
            .into_values()
            .chain(std::mem::take(&mut self.calls_by_item_id).into_values())
            .chain(std::mem::take(&mut self.calls_by_id).into_keys())
        {
            if seen.insert(id.clone()) {
                out.push(ModelStreamEvent::ToolCallEnd { id });
            }
        }
    }
}

fn extract_reasoning_summary_text(item: &Value) -> String {
    let Some(parts) = item["summary"].as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part["text"].as_str().filter(|s| !s.is_empty()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

fn extract_delta<F>(payload: &Value, wrap: F) -> Vec<ModelStreamEvent>
where
    F: FnOnce(String) -> ModelStreamEvent,
{
    payload["delta"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| vec![wrap(s.to_owned())])
        .unwrap_or_default()
}

fn extract_responses_usage(usage: &Value) -> Option<TokenUsage> {
    let obj = usage.as_object()?;
    let total_input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = obj
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // 设计意图：与 Chat Completions 相同，Responses API 的 input_tokens 也包含 cached_tokens，必须去重。
    Some(TokenUsage {
        input_tokens: total_input.saturating_sub(cached_tokens),
        output_tokens,
        cache_read_tokens: cached_tokens,
        cache_write_tokens: 0,
    })
}

fn parse_responses_error(payload: &Value) -> ProviderError {
    let err_obj = if payload["response"]["error"].is_object() {
        &payload["response"]["error"]
    } else if payload["error"].is_object() {
        &payload["error"]
    } else {
        payload
    };

    let err_type = err_obj["type"].as_str().unwrap_or("");
    let code = err_obj["code"].as_str().unwrap_or("");
    let status = err_obj["code"]
        .as_u64()
        .or_else(|| err_obj["status"].as_u64())
        .and_then(|v| u16::try_from(v).ok());
    let message = err_obj["message"]
        .as_str()
        .unwrap_or("OpenAI Responses stream error")
        .to_owned();

    classify_stream_error(err_type, code, status, message)
}
