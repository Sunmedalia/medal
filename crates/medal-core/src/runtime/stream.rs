//! 流式响应增量归并器（`StreamAccumulator`）与单步模型输出（`ModelStepOutcome`）。

use std::collections::{BTreeMap, HashMap};

use medal_protocol::{
    AgentEvent, ContentBlock, StopReason, TokenUsage, ToolCall, ToolCallId, TurnId,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::pipeline::MalformedInputMap;
use crate::ports::ModelStreamEvent;

pub(super) struct PendingToolCall {
    id: ToolCallId,
    name: String,
    args_buf: String,
    pub(super) ended: bool,
}

#[derive(Default)]
pub(super) struct StreamAccumulator {
    completed_thinking: Vec<ContentBlock>,
    thinking_buf: String,
    thinking_sig: Option<String>,
    redacted_thinking: bool,
    thinking_active: bool,
    pub(super) text_buf: String,
    tool_order: Vec<ToolCallId>,
    pub(super) tool_map: BTreeMap<ToolCallId, PendingToolCall>,
    /// 当上游兼容网关在同一响应内复用相同线协议 `ToolCallId` 发起不同工具调用时，映射至消歧后的唯一 ID。
    active_tool_aliases: HashMap<ToolCallId, ToolCallId>,
    duplicate_id_seq: usize,
    pub(super) usage: TokenUsage,
    pub(super) emitted_any_delta: bool,
}

pub(super) struct ModelStepOutcome {
    pub(super) assistant_blocks: Vec<ContentBlock>,
    pub(super) tool_calls: Vec<ToolCall>,
    pub(super) malformed_inputs: MalformedInputMap,
    pub(super) dropped_truncated_tools: Vec<String>,
    pub(super) usage: TokenUsage,
    pub(super) stop_reason: StopReason,
}

impl ModelStepOutcome {
    /// 判断本次推理步是否产出了任何非空白正文文本（用于识别空回复或纯思考回复）。
    pub(super) fn has_non_empty_text(&self) -> bool {
        self.assistant_blocks.iter().any(|block| match block {
            ContentBlock::Text { text } => !text.trim().is_empty(),
            _ => false,
        })
    }
}

impl StreamAccumulator {
    fn flush_current_thinking(&mut self) {
        if self.thinking_active
            || !self.thinking_buf.is_empty()
            || self.thinking_sig.is_some()
            || self.redacted_thinking
        {
            self.completed_thinking.push(ContentBlock::Thinking {
                text: std::mem::take(&mut self.thinking_buf),
                signature: self.thinking_sig.take(),
                redacted: self.redacted_thinking,
            });
            self.redacted_thinking = false;
            self.thinking_active = false;
        }
    }

    fn disambiguate_tool_id(&mut self, wire_id: &ToolCallId) -> ToolCallId {
        loop {
            self.duplicate_id_seq = self.duplicate_id_seq.saturating_add(1);
            let candidate = format!("{}_dup{}", wire_id.as_str(), self.duplicate_id_seq);
            if let Ok(parsed) = ToolCallId::new(candidate)
                && !self.tool_map.contains_key(&parsed)
            {
                return parsed;
            }
        }
    }

    async fn handle_tool_call_start(
        &mut self,
        turn_id: TurnId,
        id: ToolCallId,
        name: String,
        event_tx: &mpsc::Sender<AgentEvent>,
    ) {
        self.emitted_any_delta = true;
        let current_id = self
            .active_tool_aliases
            .get(&id)
            .cloned()
            .unwrap_or_else(|| id.clone());
        let call_id = if let Some(existing) = self.tool_map.get_mut(&current_id) {
            // 同一进行中调用的重复 start 帧（未结束、未积累参数且名称一致或补齐名称）直接归并；
            // 若已有参数/已结束/工具名不同，则属于上游复用 ID 的新调用，必须消歧新建槽位防止 JSON 拼接损坏。
            let is_same_in_flight = !existing.ended
                && existing.args_buf.is_empty()
                && (existing.name.is_empty() || name.is_empty() || existing.name == name);
            if is_same_in_flight {
                if existing.name.is_empty() && !name.is_empty() {
                    existing.name.clone_from(&name);
                }
                return;
            }
            let unique_id = self.disambiguate_tool_id(&id);
            self.active_tool_aliases.insert(id, unique_id.clone());
            unique_id
        } else {
            self.active_tool_aliases.remove(&id);
            id
        };

        self.tool_order.push(call_id.clone());
        self.tool_map.insert(
            call_id.clone(),
            PendingToolCall {
                id: call_id.clone(),
                name: name.clone(),
                args_buf: String::new(),
                ended: false,
            },
        );
        let _ = event_tx
            .send(AgentEvent::ModelToolCallDelta {
                turn_id,
                call_id,
                name: Some(name),
                args_delta: String::new(),
            })
            .await;
    }

    pub(super) async fn apply_event(
        &mut self,
        turn_id: TurnId,
        evt: ModelStreamEvent,
        event_tx: &mpsc::Sender<AgentEvent>,
    ) {
        match evt {
            ModelStreamEvent::TextDelta(delta) => {
                self.emitted_any_delta = true;
                self.text_buf.push_str(&delta);
                let _ = event_tx
                    .send(AgentEvent::ModelTextDelta { turn_id, delta })
                    .await;
            }
            ModelStreamEvent::ThinkingDelta(delta) => {
                // 若前一个思考块已收到加密签名或处于脱敏态，先落块再开启新块，防止签名串块
                if self.redacted_thinking || self.thinking_sig.is_some() {
                    self.flush_current_thinking();
                }
                self.thinking_active = true;
                self.emitted_any_delta = true;
                self.thinking_buf.push_str(&delta);
                let _ = event_tx
                    .send(AgentEvent::ModelThinkingDelta { turn_id, delta })
                    .await;
            }
            ModelStreamEvent::ThinkingSignature(sig) => {
                self.thinking_active = true;
                // 设计意图：Anthropic SSE 可能把单个 thinking 块的 signature 拆成多帧 signature_delta 下发，
                // 必须拼接而非覆盖。
                self.thinking_sig
                    .get_or_insert_with(String::new)
                    .push_str(&sig);
            }
            ModelStreamEvent::RedactedThinking => {
                self.flush_current_thinking();
                self.thinking_active = true;
                self.redacted_thinking = true;
            }
            ModelStreamEvent::ToolCallStart { id, name } => {
                self.handle_tool_call_start(turn_id, id, name, event_tx)
                    .await;
            }
            ModelStreamEvent::ToolCallArgsDelta { id, delta } => {
                let effective_id = self.active_tool_aliases.get(&id).cloned().unwrap_or(id);
                if let Some(pending) = self.tool_map.get_mut(&effective_id) {
                    self.emitted_any_delta = true;
                    pending.args_buf.push_str(&delta);
                    let _ = event_tx
                        .send(AgentEvent::ModelToolCallDelta {
                            turn_id,
                            call_id: effective_id,
                            name: None,
                            args_delta: delta,
                        })
                        .await;
                }
            }
            ModelStreamEvent::ToolCallEnd { id } => {
                let effective_id = self.active_tool_aliases.get(&id).cloned().unwrap_or(id);
                if let Some(pending) = self.tool_map.get_mut(&effective_id) {
                    pending.ended = true;
                }
            }
            ModelStreamEvent::Usage(u) => {
                self.usage.accumulate(&u);
            }
            ModelStreamEvent::Done { .. } => {} // 由 consume_model_stream 处理
        }
    }

    pub(super) fn all_tool_calls_complete_and_valid(&self) -> bool {
        !self.tool_map.is_empty()
            && self.tool_map.values().all(|call| {
                if !call.ended || call.name.trim().is_empty() {
                    return false;
                }
                let trimmed = call.args_buf.trim();
                trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_ok()
            })
    }

    /// 丢弃因 `MaxTokens` 截断而未闭合或 JSON 残缺的工具调用，返回被丢弃的工具名称列表。
    pub(super) fn drop_incomplete_tool_calls(&mut self) -> Vec<String> {
        let mut dropped_names = Vec::new();
        let mut kept_order = Vec::with_capacity(self.tool_order.len());
        for id in std::mem::take(&mut self.tool_order) {
            let is_valid = self.tool_map.get(&id).is_some_and(|call| {
                if !call.ended || call.name.trim().is_empty() {
                    return false;
                }
                let trimmed = call.args_buf.trim();
                trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_ok()
            });
            if is_valid {
                kept_order.push(id);
            } else if let Some(removed) = self.tool_map.remove(&id) {
                let label = if removed.name.trim().is_empty() {
                    removed.id.as_str().to_owned()
                } else {
                    removed.name
                };
                dropped_names.push(label);
            }
        }
        self.tool_order = kept_order;
        dropped_names
    }

    pub(super) fn finalize(
        mut self,
        stop_reason: StopReason,
        dropped_truncated_tools: Vec<String>,
    ) -> ModelStepOutcome {
        self.flush_current_thinking();
        let mut assistant_blocks = self.completed_thinking;
        if !self.text_buf.is_empty() {
            assistant_blocks.push(ContentBlock::Text {
                text: self.text_buf,
            });
        }

        let mut tool_calls = Vec::new();
        let mut malformed_inputs = HashMap::new();
        for call_id in self.tool_order {
            if let Some(pending) = self.tool_map.remove(&call_id) {
                let raw_trimmed = pending.args_buf.trim();
                let input: Value = if raw_trimmed.is_empty() {
                    json!({})
                } else {
                    match serde_json::from_str::<Value>(raw_trimmed) {
                        Ok(val) => val,
                        Err(err) => {
                            malformed_inputs.insert(pending.id.clone(), err.to_string());
                            Value::String(pending.args_buf)
                        }
                    }
                };

                assistant_blocks.push(ContentBlock::ToolUse {
                    id: pending.id.clone(),
                    name: pending.name.clone(),
                    input: input.clone(),
                });
                tool_calls.push(ToolCall {
                    id: pending.id,
                    name: pending.name,
                    input,
                });
            }
        }

        ModelStepOutcome {
            assistant_blocks,
            tool_calls,
            malformed_inputs,
            dropped_truncated_tools,
            usage: self.usage,
            stop_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disambiguates_duplicate_wire_tool_call_ids_without_corrupting_json() {
        let (tx, _rx) = mpsc::channel(32);
        let turn_id = TurnId::new();
        let dup_id = ToolCallId::new("call_0").unwrap();
        let mut acc = StreamAccumulator::default();

        // 第一次调用
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallStart {
                id: dup_id.clone(),
                name: "read_file".to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallArgsDelta {
                id: dup_id.clone(),
                delta: r#"{"path":"a.rs"}"#.to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallEnd { id: dup_id.clone() },
            &tx,
        )
        .await;

        // 第二次调用复用了相同的线协议 ID "call_0"
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallStart {
                id: dup_id.clone(),
                name: "read_file".to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallArgsDelta {
                id: dup_id.clone(),
                delta: r#"{"path":"b.rs"}"#.to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(turn_id, ModelStreamEvent::ToolCallEnd { id: dup_id }, &tx)
            .await;

        assert!(acc.all_tool_calls_complete_and_valid());
        let outcome = acc.finalize(StopReason::ToolUse, Vec::new());
        assert!(outcome.malformed_inputs.is_empty());
        assert_eq!(outcome.tool_calls.len(), 2);
        assert_ne!(outcome.tool_calls[0].id, outcome.tool_calls[1].id);
        assert_eq!(outcome.tool_calls[0].input, json!({"path": "a.rs"}));
        assert_eq!(outcome.tool_calls[1].input, json!({"path": "b.rs"}));
    }

    #[tokio::test]
    async fn drop_incomplete_tool_calls_returns_dropped_tool_names() {
        let (tx, _rx) = mpsc::channel(32);
        let turn_id = TurnId::new();
        let mut acc = StreamAccumulator::default();

        let ok_id = ToolCallId::new("ok_1").unwrap();
        let cut_id = ToolCallId::new("cut_2").unwrap();
        for evt in [
            ModelStreamEvent::ToolCallStart {
                id: ok_id.clone(),
                name: "read_file".to_owned(),
            },
            ModelStreamEvent::ToolCallArgsDelta {
                id: ok_id.clone(),
                delta: r#"{"path":"lib.rs"}"#.to_owned(),
            },
            ModelStreamEvent::ToolCallEnd { id: ok_id },
            ModelStreamEvent::ToolCallStart {
                id: cut_id.clone(),
                name: "edit_file".to_owned(),
            },
            ModelStreamEvent::ToolCallArgsDelta {
                id: cut_id,
                delta: r#"{"path":"lib.rs","new_text":"trunc"#.to_owned(),
            },
        ] {
            acc.apply_event(turn_id, evt, &tx).await;
        }

        let dropped = acc.drop_incomplete_tool_calls();
        assert_eq!(dropped, vec!["edit_file".to_owned()]);
        let outcome = acc.finalize(StopReason::MaxTokens, dropped);
        assert_eq!(outcome.tool_calls.len(), 1);
        assert_eq!(outcome.tool_calls[0].name, "read_file");
        assert_eq!(
            outcome.dropped_truncated_tools,
            vec!["edit_file".to_owned()]
        );
    }
}
