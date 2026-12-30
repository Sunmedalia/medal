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
    pub(super) usage: TokenUsage,
    pub(super) emitted_any_delta: bool,
}

pub(super) struct ModelStepOutcome {
    pub(super) assistant_blocks: Vec<ContentBlock>,
    pub(super) tool_calls: Vec<ToolCall>,
    pub(super) malformed_inputs: MalformedInputMap,
    pub(super) usage: TokenUsage,
    pub(super) stop_reason: StopReason,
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
                self.emitted_any_delta = true;
                if let Some(existing) = self.tool_map.get_mut(&id) {
                    if existing.name.is_empty() && !name.is_empty() {
                        existing.name.clone_from(&name);
                    }
                    return;
                }
                self.tool_order.push(id.clone());
                self.tool_map.insert(
                    id.clone(),
                    PendingToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        args_buf: String::new(),
                        ended: false,
                    },
                );
                let _ = event_tx
                    .send(AgentEvent::ModelToolCallDelta {
                        turn_id,
                        call_id: id,
                        name: Some(name),
                        args_delta: String::new(),
                    })
                    .await;
            }
            ModelStreamEvent::ToolCallArgsDelta { id, delta } => {
                if let Some(pending) = self.tool_map.get_mut(&id) {
                    self.emitted_any_delta = true;
                    pending.args_buf.push_str(&delta);
                    let _ = event_tx
                        .send(AgentEvent::ModelToolCallDelta {
                            turn_id,
                            call_id: id,
                            name: None,
                            args_delta: delta,
                        })
                        .await;
                }
            }
            ModelStreamEvent::ToolCallEnd { id } => {
                if let Some(pending) = self.tool_map.get_mut(&id) {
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

    pub(super) fn drop_incomplete_tool_calls(&mut self) -> usize {
        let before = self.tool_map.len();
        self.tool_map.retain(|_, call| {
            if !call.ended || call.name.trim().is_empty() {
                return false;
            }
            let trimmed = call.args_buf.trim();
            trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_ok()
        });
        self.tool_order.retain(|id| self.tool_map.contains_key(id));
        before.saturating_sub(self.tool_map.len())
    }

    pub(super) fn finalize(mut self, stop_reason: StopReason) -> ModelStepOutcome {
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
            usage: self.usage,
            stop_reason,
        }
    }
}
