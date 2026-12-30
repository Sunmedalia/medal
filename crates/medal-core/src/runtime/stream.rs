//! 流式响应增量归并器（`StreamAccumulator`）与单步模型输出（`ModelStepOutcome`）。

use std::collections::{BTreeMap, HashMap};

use medal_protocol::{
    AgentEvent, ContentBlock, StopReason, TokenUsage, ToolCall, ToolCallId, TurnId,
    floor_char_boundary,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::pipeline::MalformedInputMap;
use crate::ports::ModelStreamEvent;

/// 上游主流模型接口（含 OpenAI Responses / Chat API）允许的 `tool_call.id` 最大 ASCII 长度。
const MAX_WIRE_TOOL_CALL_ID_LEN: usize = 40;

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
    /// 按线协议 `ToolCallId` 维护当前尚未闭合的活跃调用栈，支持并发/交错复用同 ID 的消歧路由。
    open_wire_calls: HashMap<ToolCallId, Vec<ToolCallId>>,
    /// 记录线协议 `ToolCallId` 最近一次映射的内部 ID（供闭合后迟到增量安全兜底）。
    last_wire_alias: HashMap<ToolCallId, ToolCallId>,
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
        let raw = wire_id.as_str();
        loop {
            self.duplicate_id_seq = self.duplicate_id_seq.saturating_add(1);
            let suffix = format!("_d{}", self.duplicate_id_seq);
            let max_prefix = MAX_WIRE_TOOL_CALL_ID_LEN.saturating_sub(suffix.len());
            let prefix_end = floor_char_boundary(raw, raw.len().min(max_prefix));
            let prefix = &raw[..prefix_end];
            let candidate = if prefix.is_empty() {
                format!("c{suffix}")
            } else {
                format!("{prefix}{suffix}")
            };
            if let Ok(parsed) = ToolCallId::new(candidate)
                && !self.tool_map.contains_key(&parsed)
            {
                return parsed;
            }
        }
    }

    fn resolve_active_id(&self, wire_id: &ToolCallId) -> ToolCallId {
        self.open_wire_calls
            .get(wire_id)
            .and_then(|stack| stack.last())
            .or_else(|| self.last_wire_alias.get(wire_id))
            .cloned()
            .unwrap_or_else(|| wire_id.clone())
    }

    async fn handle_tool_call_start(
        &mut self,
        turn_id: TurnId,
        id: ToolCallId,
        name: String,
        event_tx: &mpsc::Sender<AgentEvent>,
    ) {
        self.emitted_any_delta = true;
        if let Some(open_id) = self
            .open_wire_calls
            .get(&id)
            .and_then(|stack| stack.last())
            .cloned()
            && let Some(existing) = self.tool_map.get_mut(&open_id)
            && !existing.ended
        {
            // 仅当既有槽位尚无名称（补全名称）或后续帧名称为空（冗余 start 帧）时归并到同一调用；
            // 若新旧均携带非空工具名，说明上游在同一响应内并发/连续复用了同一线协议 ID，必须消歧新建槽位。
            if name.is_empty() {
                return;
            }
            if existing.name.is_empty() {
                existing.name.clone_from(&name);
                let _ = event_tx
                    .send(AgentEvent::ModelToolCallDelta {
                        turn_id,
                        call_id: open_id,
                        name: Some(name),
                        args_delta: String::new(),
                    })
                    .await;
                return;
            }
        }

        let call_id = if self.tool_map.contains_key(&id) {
            self.disambiguate_tool_id(&id)
        } else {
            id.clone()
        };

        self.open_wire_calls
            .entry(id.clone())
            .or_default()
            .push(call_id.clone());
        self.last_wire_alias.insert(id, call_id.clone());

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
                let effective_id = self.resolve_active_id(&id);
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
                let effective_id = self.resolve_active_id(&id);
                if let Some(pending) = self.tool_map.get_mut(&effective_id) {
                    pending.ended = true;
                }
                if let Some(stack) = self.open_wire_calls.get_mut(&id) {
                    let _ = stack.pop();
                    if stack.is_empty() {
                        self.open_wire_calls.remove(&id);
                    }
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

    /// 丢弃因 `MaxTokens` 截断而未闭合或 JSON 残缺的工具调用，返回 `(call_id, label)` 列表。
    pub(super) fn drop_incomplete_tool_calls(&mut self) -> Vec<(ToolCallId, String)> {
        let mut dropped = Vec::new();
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
                dropped.push((removed.id, label));
            }
        }
        self.tool_order = kept_order;
        dropped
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
        assert_eq!(outcome.malformed_inputs.len(), 0);
        assert_eq!(outcome.tool_calls.len(), 2);
        assert_ne!(outcome.tool_calls[0].id, outcome.tool_calls[1].id);
        assert_eq!(outcome.tool_calls[0].input, json!({"path": "a.rs"}));
        assert_eq!(outcome.tool_calls[1].input, json!({"path": "b.rs"}));
    }

    #[tokio::test]
    async fn disambiguated_ids_respect_40_char_wire_limit_and_separate_simultaneous_same_name_starts()
     {
        let (tx, _rx) = mpsc::channel(32);
        let turn_id = TurnId::new();
        // 40 字符上限的原始 ID
        let long_id = ToolCallId::new("call_01234567890123456789012345678901234").unwrap();
        assert_eq!(long_id.as_str().len(), 40);
        let mut acc = StreamAccumulator::default();

        // 两个连续同 ID 同名 Start 在参数到达前发射：必须消歧为两个独立调用而非合并
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallStart {
                id: long_id.clone(),
                name: "read_file".to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallStart {
                id: long_id.clone(),
                name: "read_file".to_owned(),
            },
            &tx,
        )
        .await;
        // 后开启的先完成，再完成先开启的
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallArgsDelta {
                id: long_id.clone(),
                delta: r#"{"path":"second.rs"}"#.to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallEnd {
                id: long_id.clone(),
            },
            &tx,
        )
        .await;
        acc.apply_event(
            turn_id,
            ModelStreamEvent::ToolCallArgsDelta {
                id: long_id.clone(),
                delta: r#"{"path":"first.rs"}"#.to_owned(),
            },
            &tx,
        )
        .await;
        acc.apply_event(turn_id, ModelStreamEvent::ToolCallEnd { id: long_id }, &tx)
            .await;

        assert!(acc.all_tool_calls_complete_and_valid());
        let outcome = acc.finalize(StopReason::ToolUse, Vec::new());
        assert_eq!(outcome.tool_calls.len(), 2);
        assert_ne!(outcome.tool_calls[0].id, outcome.tool_calls[1].id);
        for call in &outcome.tool_calls {
            assert!(
                call.id.as_str().len() <= MAX_WIRE_TOOL_CALL_ID_LEN,
                "disambiguated call_id exceeded 40 chars: {} (len={})",
                call.id,
                call.id.as_str().len()
            );
        }
        assert_eq!(outcome.tool_calls[0].input, json!({"path": "first.rs"}));
        assert_eq!(outcome.tool_calls[1].input, json!({"path": "second.rs"}));
    }

    #[tokio::test]
    async fn drop_incomplete_tool_calls_returns_dropped_ids_and_names() {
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
                id: cut_id.clone(),
                delta: r#"{"path":"lib.rs","new_text":"trunc"#.to_owned(),
            },
        ] {
            acc.apply_event(turn_id, evt, &tx).await;
        }

        let dropped = acc.drop_incomplete_tool_calls();
        assert_eq!(dropped, vec![(cut_id, "edit_file".to_owned())]);
        let dropped_names: Vec<String> = dropped.into_iter().map(|(_, name)| name).collect();
        let outcome = acc.finalize(StopReason::MaxTokens, dropped_names);
        assert_eq!(outcome.tool_calls.len(), 1);
        assert_eq!(outcome.tool_calls[0].name, "read_file");
        assert_eq!(
            outcome.dropped_truncated_tools,
            vec!["edit_file".to_owned()]
        );
    }
}
