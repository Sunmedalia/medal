//! 非交互模式的结构化输出接收器：支持 `text`、`json` 与 `stream-json`（NDJSON）。

use std::io::Write;
use std::path::Path;

use medal_protocol::{AgentEvent, SessionId, StopReason, TokenUsage};
use medal_provider::ModelPricing;
use serde::Serialize;

use crate::cli::OutputFormatArg;
use crate::error::CliError;
use crate::render::TerminalRenderer;

/// 统一的事件渲染与结构化汇总抽象，屏蔽 `text`、`json` 与 `stream-json` 差异。
pub enum HeadlessSink<W: Write> {
    /// 传统人类可读流式终端渲染（兼容 `medal run` 既有契约）。
    Text {
        /// 底层流式终端渲染器。
        renderer: TerminalRenderer<W>,
        /// 当前推理步收集的正文文本。
        step_text: String,
        /// 本轮最后收集到的非空助手文本（用于 `-o/--output-last-message`）。
        last_text: String,
    },
    /// 在 Turn 结束时将单条完整结构化 JSON 写入输出流。
    Json {
        /// 输出写入端。
        out: W,
        /// 可选价格估算器。
        pricing: Option<ModelPricing>,
        /// 当前推理步收集的正文文本。
        step_text: String,
        /// 本轮最后收集到的非空助手文本。
        last_text: String,
        /// 累计工具调用次数。
        tool_calls: usize,
        /// 累计错误计数。
        tool_errors: usize,
        /// 累计 Token 消耗。
        usage: TokenUsage,
        /// 运行时最后报错消息（如有）。
        error_message: Option<String>,
    },
    /// 实时按行输出单条 JSON 序列化后的 [`AgentEvent`]（NDJSON）。
    StreamJson {
        /// 输出写入端。
        out: W,
        /// 当前推理步收集的正文文本。
        step_text: String,
        /// 本轮最后收集到的非空助手文本。
        last_text: String,
    },
}

impl<W: Write> std::fmt::Debug for HeadlessSink<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text { .. } => f.debug_struct("HeadlessSink::Text").finish_non_exhaustive(),
            Self::Json { .. } => f.debug_struct("HeadlessSink::Json").finish_non_exhaustive(),
            Self::StreamJson { .. } => f
                .debug_struct("HeadlessSink::StreamJson")
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Serialize)]
struct JsonRunSummary<'a> {
    session_id: SessionId,
    model: &'a str,
    stop_reason: StopReason,
    text: &'a str,
    tool_calls: usize,
    tool_errors: usize,
    usage: TokenUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

impl<W: Write> HeadlessSink<W> {
    /// 根据 CLI `--output-format` 构造对应的无头输出接收器。
    pub fn new(
        format: OutputFormatArg,
        out: W,
        renderer: Option<TerminalRenderer<W>>,
        pricing: Option<ModelPricing>,
    ) -> Option<Self> {
        match format {
            OutputFormatArg::Text => renderer.map(|r| Self::Text {
                renderer: r,
                step_text: String::new(),
                last_text: String::new(),
            }),
            OutputFormatArg::Json => Some(Self::Json {
                out,
                pricing,
                step_text: String::new(),
                last_text: String::new(),
                tool_calls: 0,
                tool_errors: 0,
                usage: TokenUsage::default(),
                error_message: None,
            }),
            OutputFormatArg::StreamJson => Some(Self::StreamJson {
                out,
                step_text: String::new(),
                last_text: String::new(),
            }),
        }
    }

    /// 消费单条下行 [`AgentEvent`] 并输出或缓冲。
    pub fn on_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        match self {
            Self::Text {
                renderer,
                step_text,
                last_text,
            } => {
                track_last_text(event, step_text, last_text);
                renderer.render_event(event)?;
            }
            Self::Json {
                step_text,
                last_text,
                tool_calls,
                tool_errors,
                usage,
                error_message,
                ..
            } => {
                track_last_text(event, step_text, last_text);
                match event {
                    AgentEvent::ToolFinished { is_error, .. } => {
                        // 策略拒绝或工具未知时只有完成事件。
                        *tool_calls = tool_calls.saturating_add(1);
                        *tool_errors = tool_errors.saturating_add(usize::from(*is_error));
                    }
                    AgentEvent::TurnCompleted { usage: u, .. } => {
                        usage.accumulate(u);
                    }
                    AgentEvent::Error { message, .. } => {
                        *error_message = Some(message.clone());
                    }
                    _ => {}
                }
            }
            Self::StreamJson {
                out,
                step_text,
                last_text,
            } => {
                track_last_text(event, step_text, last_text);
                serde_json::to_writer(&mut *out, event)
                    .map_err(|err| CliError::Parse(format!("failed to serialize event: {err}")))?;
                writeln!(out)?;
                out.flush()?;
            }
        }
        Ok(())
    }

    /// 向流式渲染器写入一条辅助通知（非 `Text` 模式下静默跳过，避免污染 JSON 流）。
    pub fn write_notice(&mut self, msg: &str) -> Result<(), CliError> {
        if let Self::Text { renderer, .. } = self {
            renderer.write_notice(msg)?;
        }
        Ok(())
    }

    /// 结束当前无头任务，刷新输出并在 `Json` 模式下写出汇总 JSON，同时返回最后一段正文文本。
    pub fn finish(
        self,
        session_id: SessionId,
        model: &str,
        stop_reason: StopReason,
    ) -> Result<String, CliError> {
        match self {
            Self::Text {
                step_text,
                last_text,
                ..
            }
            | Self::StreamJson {
                step_text,
                last_text,
                ..
            } => Ok(if step_text.trim().is_empty() {
                last_text
            } else {
                step_text
            }),
            Self::Json {
                mut out,
                pricing,
                step_text,
                last_text,
                tool_calls,
                tool_errors,
                usage,
                error_message,
            } => {
                let final_text = if step_text.trim().is_empty() {
                    last_text
                } else {
                    step_text
                };
                let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(usage));
                let summary = JsonRunSummary {
                    session_id,
                    model,
                    stop_reason,
                    text: &final_text,
                    tool_calls,
                    tool_errors,
                    usage,
                    estimated_cost_usd,
                    error: error_message.as_deref(),
                };
                serde_json::to_writer_pretty(&mut out, &summary).map_err(|err| {
                    CliError::Parse(format!("failed to serialize summary: {err}"))
                })?;
                writeln!(out)?;
                out.flush()?;
                Ok(final_text)
            }
        }
    }
}

/// 若配置了 `-o/--output-last-message`，将最后一条助手正文文本写入目标文件。
pub fn write_last_message_file(path: &Path, content: &str) -> Result<(), CliError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;
    Ok(())
}

fn track_last_text(event: &AgentEvent, step_text: &mut String, last_text: &mut String) {
    match event {
        AgentEvent::ModelTextDelta { delta, .. } => {
            step_text.push_str(delta);
        }
        AgentEvent::StepRetry { .. } | AgentEvent::ModelStepReset { .. } => {
            step_text.clear();
        }
        AgentEvent::ToolStarted { .. } | AgentEvent::ToolFinished { .. } => {
            if !step_text.trim().is_empty() {
                *last_text = std::mem::take(step_text);
            }
            step_text.clear();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ToolCallId, TurnId};
    use serde_json::Value;

    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn json_and_stream_json_sinks_emit_valid_machine_readable_outputs() {
        let sid = SessionId::new();
        let tid = TurnId::new();
        let cid = ToolCallId::new("c1").unwrap();
        let events = [
            AgentEvent::TurnStarted { turn_id: tid },
            AgentEvent::ToolStarted {
                turn_id: tid,
                call_id: cid.clone(),
                tool_name: "read_file".to_owned(),
                input: None,
            },
            AgentEvent::ToolFinished {
                turn_id: tid,
                call_id: cid,
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "ok".to_owned(),
                output: None,
                spill_path: None,
                original_output_bytes: None,
            },
            AgentEvent::StepRetry {
                turn_id: tid,
                attempt: 1,
                max_attempts: 5,
                reason: "rate limited".to_owned(),
                delay_ms: 1500,
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "attempting write".to_owned(),
            },
            // 拒绝的工具只有结束事件，也应计数并分隔两次助手响应。
            AgentEvent::ToolFinished {
                turn_id: tid,
                call_id: ToolCallId::new("c2").unwrap(),
                tool_name: "write_file".to_owned(),
                is_error: true,
                output_preview: "denied".to_owned(),
                output: None,
                spill_path: None,
                original_output_bytes: None,
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "final answer".to_owned(),
            },
            AgentEvent::TurnCompleted {
                turn_id: tid,
                usage: TokenUsage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        ];

        let mut json_buf = Vec::new();
        let mut json_sink = HeadlessSink::new(
            OutputFormatArg::Json,
            &mut json_buf,
            None,
            Some(ModelPricing {
                input_per_mtok: 2.0,
                output_per_mtok: 10.0,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            }),
        )
        .unwrap();
        for evt in &events {
            json_sink.on_event(evt).unwrap();
        }
        let text = json_sink
            .finish(sid, "claude-sonnet-5-6", StopReason::EndTurn)
            .unwrap();
        assert_eq!(text, "final answer");
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["text"], "final answer");
        assert_eq!(parsed["tool_calls"], 2);
        assert_eq!(parsed["tool_errors"], 1);
        assert_eq!(parsed["usage"]["output_tokens"], 20);

        let mut stream_buf = Vec::new();
        let mut stream_sink =
            HeadlessSink::new(OutputFormatArg::StreamJson, &mut stream_buf, None, None).unwrap();
        for evt in &events {
            stream_sink.on_event(evt).unwrap();
        }
        let _ = stream_sink
            .finish(sid, "claude-sonnet-5-6", StopReason::EndTurn)
            .unwrap();
        let lines: Vec<&str> = std::str::from_utf8(&stream_buf).unwrap().lines().collect();
        assert_eq!(lines.len(), events.len());
        let mut saw_step_retry = false;
        for line in lines {
            let parsed_evt: Value = serde_json::from_str(line).unwrap();
            if parsed_evt["event"] == "step_retry" {
                saw_step_retry = true;
                assert_eq!(parsed_evt["attempt"], 1);
                assert_eq!(parsed_evt["max_attempts"], 5);
                assert_eq!(parsed_evt["delay_ms"], 1500);
            }
        }
        assert!(saw_step_retry);
    }

    #[test]
    fn headless_sink_clears_partial_step_text_on_step_retry_and_model_step_reset() {
        let sid = SessionId::new();
        let tid = TurnId::new();
        let events = [
            AgentEvent::TurnStarted { turn_id: tid },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "aborted partial ".to_owned(),
            },
            AgentEvent::StepRetry {
                turn_id: tid,
                attempt: 1,
                max_attempts: 3,
                reason: "stream truncated".to_owned(),
                delay_ms: 500,
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "interrupted draft ".to_owned(),
            },
            AgentEvent::ModelStepReset {
                turn_id: tid,
                reason: "turn duration timeout".to_owned(),
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "clean final answer".to_owned(),
            },
            AgentEvent::TurnCompleted {
                turn_id: tid,
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        ];

        // 1. JSON mode must NOT concatenate aborted partial text before retried/final text
        let mut json_buf = Vec::new();
        let mut json_sink =
            HeadlessSink::new(OutputFormatArg::Json, &mut json_buf, None, None).unwrap();
        for evt in &events {
            json_sink.on_event(evt).unwrap();
        }
        let json_last = json_sink
            .finish(sid, "claude-sonnet-5-6", StopReason::EndTurn)
            .unwrap();
        assert_eq!(json_last, "clean final answer");
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["text"], "clean final answer");

        // 2. StreamJson mode returns clean last_text for `-o` and emits structured records for StepRetry & ModelStepReset
        let mut stream_buf = Vec::new();
        let mut stream_sink =
            HeadlessSink::new(OutputFormatArg::StreamJson, &mut stream_buf, None, None).unwrap();
        for evt in &events {
            stream_sink.on_event(evt).unwrap();
        }
        let stream_last = stream_sink
            .finish(sid, "claude-sonnet-5-6", StopReason::EndTurn)
            .unwrap();
        assert_eq!(stream_last, "clean final answer");
        let records: Vec<Value> = std::str::from_utf8(&stream_buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(records.iter().any(|r| r["event"] == "step_retry"));
        assert!(records.iter().any(|r| {
            r["event"] == "model_step_reset" && r["reason"] == "turn duration timeout"
        }));

        // 3. Text mode also returns clean last_text for `-o`
        let renderer = TerminalRenderer::new(Vec::new(), crate::render::Theme::new(false), None);
        let mut text_sink =
            HeadlessSink::new(OutputFormatArg::Text, Vec::new(), Some(renderer), None).unwrap();
        for evt in &events {
            text_sink.on_event(evt).unwrap();
        }
        let text_last = text_sink
            .finish(sid, "claude-sonnet-5-6", StopReason::EndTurn)
            .unwrap();
        assert_eq!(text_last, "clean final answer");
    }
}
