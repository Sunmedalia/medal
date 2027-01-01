//! 异步 [`AgentEvent`] 到 TUI 视图与 Transcript 的纯函数归约器。

use std::collections::VecDeque;

use medal_protocol::{AgentEvent, StopReason, TokenUsage, ToolCallId, TurnId, UserQuestionRequest};
use serde_json::Value;

use crate::overlay_question::{PendingUserQuestion, UserQuestionOverlayState};
use crate::popup::{ActiveOverlay, ApprovalOverlayState, PendingApproval};
use crate::transcript::{TranscriptEntry, format_tool_header, render_entry_compact_with_opts};
use crate::wrap::truncate_line_to_width;

use super::events::TuiAction;
use super::turn::{ActiveToolState, StreamingToolCallState, TurnRuntimeState};
use super::{MAX_TOOL_PROGRESS_LINES, TuiState};

impl TuiState {
    /// 批量消费一组 [`AgentEvent`] 并在批末单次刷新流式 Markdown（避免逐 delta 高频重扫）。
    pub fn apply_agent_batch(
        &mut self,
        events: impl IntoIterator<Item = AgentEvent>,
        width: u16,
    ) -> Vec<TuiAction> {
        let mut actions = Vec::new();
        for event in events {
            actions.extend(self.apply_agent_event(event, width));
        }
        if let Some(flush_w) = self.pending_md_flush_width.take() {
            self.flush_streaming_markdown_scrollback(flush_w);
        }
        actions
    }

    /// 消费来自运行时的 [`AgentEvent`]，推进流式展示并按需产出后续 [`TuiAction`]。
    pub fn apply_agent_event(&mut self, event: AgentEvent, width: u16) -> Vec<TuiAction> {
        let mut actions = Vec::new();
        match event {
            AgentEvent::TurnStarted { turn_id } => self.on_turn_started(turn_id),
            AgentEvent::StepRetry {
                attempt,
                max_attempts,
                reason,
                delay_ms,
                ..
            } => self.on_step_retry(attempt, max_attempts, &reason, delay_ms, width),
            AgentEvent::ModelStepReset { reason, .. } => self.on_model_step_reset(&reason, width),
            AgentEvent::ModelToolCallDropped { call_id, .. } => {
                self.on_model_tool_call_dropped(&call_id);
            }
            AgentEvent::ModelThinkingDelta { delta, .. } => {
                self.append_thinking(&delta);
            }
            AgentEvent::ModelTextDelta { delta, .. } => {
                self.turn.retry_status = None;
                self.flush_pending_thinking(width);
                self.turn.text_bytes = self.turn.text_bytes.saturating_add(delta.len());
                self.turn.markdown.push_delta(&delta);
                if self.emits_inline_scrollback() {
                    // 延迟到批末或取帧（take_pending_scrollback）时单次刷新，避免每帧最多 128 次重复扫描
                    self.pending_md_flush_width = Some(width);
                }
            }
            AgentEvent::ModelToolCallDelta {
                call_id,
                name,
                args_delta,
                ..
            } => {
                self.turn.retry_status = None;
                self.on_model_tool_call_delta(&call_id, name, &args_delta, width);
            }
            AgentEvent::ToolStarted {
                call_id,
                tool_name,
                input,
                ..
            } => {
                self.turn.retry_status = None;
                self.on_tool_started(&call_id, tool_name, input, width);
            }
            AgentEvent::ToolProgress {
                call_id, message, ..
            } => self.on_tool_progress(&call_id, &message),
            AgentEvent::ToolFinished {
                call_id,
                tool_name,
                is_error,
                output_preview,
                output,
                spill_path,
                original_output_bytes,
                ..
            } => {
                self.on_tool_finished(
                    &call_id,
                    tool_name,
                    is_error,
                    output_preview,
                    output,
                    spill_path,
                    original_output_bytes,
                    width,
                );
            }
            AgentEvent::ApprovalRequested {
                turn_id,
                call_id,
                tool_name,
                input,
                capability,
                reason,
                options,
            } => self.on_approval_requested(
                turn_id, call_id, tool_name, input, capability, reason, options, width,
            ),
            AgentEvent::UserQuestionRequested {
                turn_id,
                call_id,
                request,
            } => self.on_user_question_requested(turn_id, call_id, request, width),
            AgentEvent::TodoListUpdated { items } => {
                self.todos = items;
            }
            AgentEvent::TurnCompleted {
                usage, stop_reason, ..
            } => self.on_turn_completed(usage, stop_reason, width, &mut actions),
            other => self.apply_control_or_error_event(other, width),
        }
        actions
    }

    fn on_turn_started(&mut self, turn_id: TurnId) {
        self.turn_pending = false;
        self.pending_md_flush_width = None;
        self.fullscreen.expanded_live_tools.clear();
        self.fullscreen.invalidate_streaming_cache();
        self.turn = TurnRuntimeState {
            turn_id: Some(turn_id),
            started_tick: self.tick_count,
            started_ms: self.elapsed_ms,
            ..TurnRuntimeState::default()
        };
        self.commit_step_watermark();
    }

    fn commit_step_watermark(&mut self) {
        self.turn.step_transcript_watermark = self.transcript.entries().len();
        self.turn.step_text_bytes_watermark = self.turn.text_bytes;
        self.turn.step_thinking_bytes_watermark = self.turn.thinking_bytes;
        self.turn.step_scrollback_flushed = false;
        self.turn.step_pending_scrollback_watermark = self.pending_scrollback.len();
    }

    fn rollback_uncommitted_step(&mut self, inline_divider: Option<String>, width: u16) {
        // 丢弃本未提交推理步尚未落盘的临时缓冲，回滚幽灵思考条目、字节计数与未消费 Scrollback 行
        self.turn.thinking_buf.clear();
        self.turn.thinking_started_tick = None;
        self.turn.thinking_started_ms = None;
        self.turn.streaming_tool_calls.clear();
        self.turn.markdown.clear();
        self.pending_md_flush_width = None;
        self.turn.text_bytes = self.turn.step_text_bytes_watermark;
        self.turn.thinking_bytes = self.turn.step_thinking_bytes_watermark;

        let target_len = self.turn.step_transcript_watermark;
        if self.transcript.truncate(target_len) {
            self.transcript_generation = self.transcript_generation.wrapping_add(1);
            let new_len = self.transcript.entries().len();
            self.fullscreen
                .expanded_entries
                .retain(|&idx, _| idx < new_len);
            self.fullscreen.inline_synced_entries =
                self.fullscreen.inline_synced_entries.min(new_len);
            if let Some(ActiveOverlay::ToolInspector(insp)) = &self.overlay
                && insp.entry_idx >= new_len
            {
                self.overlay = None;
            }
            self.fullscreen.invalidate_rendered_lines();
        } else {
            self.fullscreen.invalidate_streaming_cache();
        }

        self.pending_scrollback
            .truncate(self.turn.step_pending_scrollback_watermark);
        if self.turn.step_scrollback_flushed && self.emits_inline_scrollback() {
            if let Some(notice) = inline_divider {
                let line = truncate_line_to_width(
                    &ratatui::text::Line::from(ratatui::text::Span::styled(notice, self.theme.dim)),
                    width.max(12),
                );
                self.pending_scrollback.push(line);
            }
            self.turn.step_scrollback_flushed = false;
            self.turn.step_pending_scrollback_watermark = self.pending_scrollback.len();
        }
    }

    fn on_step_retry(
        &mut self,
        attempt: u32,
        max_attempts: u32,
        reason: &str,
        delay_ms: u64,
        width: u16,
    ) {
        let divider = format!(
            "  ↻ retrying step ({attempt}/{max_attempts}) — previous partial output discarded"
        );
        self.rollback_uncommitted_step(Some(divider), width);
        let tenths = delay_ms / 100;
        let secs = format!("{}.{}", tenths / 10, tenths % 10);
        self.turn.retry_status = Some(format!(
            "↻ Retrying step ({attempt}/{max_attempts}) in {secs}s: {reason}"
        ));
    }

    fn on_model_step_reset(&mut self, reason: &str, width: u16) {
        let divider = format!("  ↻ step reset ({reason}) — previous partial output discarded");
        self.rollback_uncommitted_step(Some(divider), width);
        self.turn.retry_status = None;
    }

    fn on_model_tool_call_dropped(&mut self, call_id: &ToolCallId) {
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        self.fullscreen.expanded_live_tools.remove(call_id);
    }

    fn on_model_tool_call_delta(
        &mut self,
        call_id: &ToolCallId,
        name: Option<String>,
        args_delta: &str,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        let cid = call_id.to_string();
        if let Some(existing) = self
            .turn
            .streaming_tool_calls
            .iter_mut()
            .find(|c| c.call_id == cid)
        {
            if existing.tool_name.is_empty()
                && let Some(n) = name
            {
                existing.set_tool_name(n);
            }
            if !args_delta.is_empty() {
                existing.append_args(args_delta);
            }
            return;
        }
        let mut st = StreamingToolCallState::new(cid, name.unwrap_or_default(), self.elapsed_ms);
        if !args_delta.is_empty() {
            st.append_args(args_delta);
        }
        self.turn.streaming_tool_calls.push(st);
    }

    fn on_tool_started(
        &mut self,
        call_id: &ToolCallId,
        tool_name: String,
        input: Option<Value>,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        self.commit_step_watermark();
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let header = format_tool_header(&tool_name, input.as_ref());
        self.turn.active_tools.push(ActiveToolState {
            call_id: cid,
            tool_name,
            header,
            input,
            started_tick: self.tick_count,
            started_ms: self.elapsed_ms,
            progress: None,
            progress_lines: VecDeque::new(),
            total_progress_lines: 0,
        });
    }

    fn on_tool_progress(&mut self, call_id: &ToolCallId, message: &str) {
        let cid = call_id.to_string();
        let Some(tool) = self.turn.active_tools.iter_mut().find(|t| t.call_id == cid) else {
            return;
        };
        let mut latest = None;
        for raw_line in message.lines() {
            let trimmed = raw_line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            if tool.progress_lines.len() >= MAX_TOOL_PROGRESS_LINES {
                tool.progress_lines.pop_front();
            }
            tool.progress_lines.push_back(trimmed.to_owned());
            tool.total_progress_lines = tool.total_progress_lines.saturating_add(1);
            latest = Some(trimmed.to_owned());
        }
        if let Some(last) = latest {
            tool.progress = Some(last);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches queued tool approval request"
    )]
    fn on_approval_requested(
        &mut self,
        turn_id: TurnId,
        call_id: ToolCallId,
        tool_name: String,
        input: Value,
        capability: medal_protocol::CapabilityKind,
        reason: String,
        options: medal_protocol::ApprovalOptions,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        self.commit_step_watermark();
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let req = PendingApproval {
            turn_id,
            call_id,
            tool_name,
            input,
            capability,
            reason,
            options,
        };
        if let Some(ActiveOverlay::Approval(app)) = &mut self.overlay {
            app.push(req);
        } else {
            let interrupted_overlay = self.overlay.is_some();
            let mut app = ApprovalOverlayState::default();
            if interrupted_overlay {
                app.selected = 3;
                app.hotkeys_armed_after_tick = self.tick_count.saturating_add(4);
            }
            app.push(req);
            self.open_overlay(ActiveOverlay::Approval(app));
            if interrupted_overlay {
                self.push_notice(
                    "approval requested (interrupted active overlay; press Esc/n or wait briefly to confirm)",
                    false,
                    width,
                );
            }
        }
    }

    fn on_user_question_requested(
        &mut self,
        turn_id: TurnId,
        call_id: ToolCallId,
        request: UserQuestionRequest,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        self.commit_step_watermark();
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let pending = PendingUserQuestion {
            turn_id,
            call_id,
            request,
        };
        if let Some(ActiveOverlay::UserQuestion(q)) = &mut self.overlay {
            q.push(pending);
        } else {
            let mut q = UserQuestionOverlayState::default();
            q.push(pending);
            self.open_overlay(ActiveOverlay::UserQuestion(q));
        }
    }

    #[expect(clippy::too_many_arguments, reason = "tool finished reducer helper")]
    fn on_tool_finished(
        &mut self,
        call_id: &ToolCallId,
        tool_name: String,
        is_error: bool,
        output_preview: String,
        output: Option<String>,
        spill_path: Option<String>,
        original_output_bytes: Option<usize>,
        width: u16,
    ) {
        // 拒绝/拦截/非法入参/未知工具可能跳过 ToolStarted 直达 ToolFinished：此处兜底落盘并清掉流式准备态
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        self.fullscreen.expanded_live_tools.remove(call_id);
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let removed = self
            .turn
            .active_tools
            .iter()
            .position(|t| t.call_id == cid)
            .map(|idx| self.turn.active_tools.remove(idx));
        let (header, input, duration_ms) = match removed {
            Some(t) => (
                t.header,
                t.input,
                self.elapsed_ms.saturating_sub(t.started_ms),
            ),
            None => (format_tool_header(&tool_name, None), None, 0),
        };
        self.push_transcript_and_scrollback(
            TranscriptEntry::ToolExecution {
                call_id: cid,
                tool_name,
                header_summary: header,
                input,
                output_preview,
                full_output: output,
                spill_path,
                original_output_bytes,
                loaded_spill_output: None,
                is_error,
                duration_ms,
            },
            width,
        );
        self.commit_step_watermark();
    }

    fn on_turn_completed(
        &mut self,
        usage: TokenUsage,
        stop_reason: StopReason,
        width: u16,
        actions: &mut Vec<TuiAction>,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        let duration_ms = self.elapsed_ms.saturating_sub(self.turn.started_ms);
        self.turn_pending = false;
        self.turn.turn_id = None;
        self.turn.retry_status = None;
        self.turn.streaming_tool_calls.clear();
        self.turn.active_tools.clear();
        self.fullscreen.expanded_live_tools.clear();
        self.steer_sent_count = 0;
        if matches!(
            self.overlay,
            Some(ActiveOverlay::Approval(_) | ActiveOverlay::UserQuestion(_))
        ) {
            self.overlay = None;
        }

        self.session.cumulative_usage.accumulate(&usage);
        let cost = self.session.pricing.map(|p| p.estimate_cost_usd(usage));
        if let Some(p) = self.session.pricing {
            self.session.estimated_cost_usd =
                Some(p.estimate_cost_usd(self.session.cumulative_usage));
        }

        self.push_transcript_and_scrollback(
            TranscriptEntry::TurnSummary {
                stop_reason,
                usage,
                duration_ms,
                estimated_cost_usd: cost,
            },
            width,
        );

        if matches!(
            stop_reason,
            StopReason::Cancelled | StopReason::Failed | StopReason::MaxSteps
        ) {
            self.follow_up_queue.clear();
        } else if let Some(next_prompt) = self.follow_up_queue.pop_front() {
            actions.push(TuiAction::SubmitPrompt(next_prompt));
        }
    }

    fn apply_control_or_error_event(&mut self, event: AgentEvent, width: u16) {
        match event {
            AgentEvent::ContextCompacted {
                checkpoint_id,
                estimated_tokens,
                ..
            } => {
                self.compacting = false;
                self.push_notice(
                    format!("compacted checkpoint {checkpoint_id} (~{estimated_tokens} tokens)"),
                    false,
                    width,
                );
            }
            AgentEvent::ContextPruned {
                pruned_count,
                saved_bytes,
                ..
            } => {
                let kb = saved_bytes / 1024;
                self.push_notice(
                    format!("pruned {pruned_count} stale tool output(s) (~{kb} KB freed)"),
                    false,
                    width,
                );
            }
            AgentEvent::PolicyModeChanged { previous, current } => {
                self.session.policy_mode = current;
                self.push_notice(
                    format!("policy mode: {previous:?} -> {current:?}"),
                    false,
                    width,
                );
            }
            AgentEvent::ThinkingChanged { thinking } => {
                self.session.thinking = thinking.mode;
                self.session.effort = thinking.effort.map(|e| e.as_str().to_owned());
                let desc = self.session.effort.as_deref().unwrap_or("disabled");
                self.push_notice(format!("thinking effort: {desc}"), false, width);
            }
            AgentEvent::ModelChanged { previous, current } => {
                self.session.model_id.clone_from(&current);
                self.push_notice(format!("model: {previous} -> {current}"), false, width);
            }
            AgentEvent::SessionRenamed { title } => {
                self.push_notice(format!("session title: {title}"), false, width);
            }
            AgentEvent::ApprovalReviewed {
                tool_name, review, ..
            } => {
                self.push_notice(format!("{tool_name} · {review}"), false, width);
            }
            AgentEvent::SessionApprovalsCleared { cleared_count } => {
                self.push_notice(
                    format!("cleared {cleared_count} session tool approval(s)"),
                    false,
                    width,
                );
            }
            AgentEvent::SessionForked { new_head_id, .. } => {
                self.push_notice(
                    format!(
                        "rewound/forked head -> {new_head_id} (workspace files on disk unchanged)"
                    ),
                    false,
                    width,
                );
            }
            AgentEvent::Error {
                code,
                message,
                recoverable,
                ..
            } => {
                self.compacting = false;
                if !recoverable {
                    self.flush_pending_thinking(width);
                    self.flush_pending_markdown(width);
                    self.turn_pending = false;
                    self.turn.turn_id = None;
                    self.turn.retry_status = None;
                    self.turn.streaming_tool_calls.clear();
                    self.turn.active_tools.clear();
                    self.fullscreen.expanded_live_tools.clear();
                    self.follow_up_queue.clear();
                    if matches!(
                        self.overlay,
                        Some(ActiveOverlay::Approval(_) | ActiveOverlay::UserQuestion(_))
                    ) {
                        self.overlay = None;
                    }
                }
                self.push_notice(format!("[error:{code:?}] {message}"), true, width);
            }
            _ => {}
        }
    }

    fn append_thinking(&mut self, delta: &str) {
        self.turn.retry_status = None;
        if self.turn.thinking_started_tick.is_none() {
            self.turn.thinking_started_tick = Some(self.tick_count);
            self.turn.thinking_started_ms = Some(self.elapsed_ms);
        }
        self.turn.thinking_bytes = self.turn.thinking_bytes.saturating_add(delta.len());
        if self.turn.thinking_buf.is_empty() {
            self.thinking_newlines = 0;
        }
        self.thinking_newlines += delta.bytes().filter(|&b| b == b'\n').count();
        self.turn.thinking_buf.push_str(delta);
    }

    pub(crate) fn thinking_line_count(&self) -> usize {
        let text = &self.turn.thinking_buf;
        if text.is_empty() {
            return 0;
        }
        self.thinking_newlines + usize::from(!text.ends_with('\n'))
    }

    fn flush_pending_thinking(&mut self, width: u16) {
        if self.turn.thinking_buf.is_empty() {
            return;
        }
        self.fullscreen.clear_selection();
        let line_count = self.thinking_line_count();
        let text = std::mem::take(&mut self.turn.thinking_buf);
        let started_ms = self
            .turn
            .thinking_started_ms
            .take()
            .unwrap_or(self.elapsed_ms);
        let _ = self.turn.thinking_started_tick.take();
        let duration_ms = self.elapsed_ms.saturating_sub(started_ms);
        let entry = TranscriptEntry::Thinking {
            text,
            duration_ms,
            line_count,
        };
        if self.emits_inline_scrollback() {
            let opts = self.md_opts();
            let rendered = render_entry_compact_with_opts(
                &entry,
                width,
                &self.theme,
                self.show_live_thinking,
                opts,
            );
            self.pending_scrollback.extend(rendered);
        }
        self.transcript.push(entry);
    }

    fn flush_pending_markdown(&mut self, width: u16) {
        self.pending_md_flush_width = None;
        self.fullscreen.invalidate_streaming_cache();
        if self.emits_inline_scrollback() {
            let opts = self.md_opts();
            let (full, tail) = self
                .turn
                .markdown
                .finish_with_opts(width, &self.theme, opts);
            if !full.is_empty() {
                self.transcript
                    .push(TranscriptEntry::AssistantMarkdown { markdown: full });
                self.pending_scrollback.extend(tail);
                self.pending_scrollback.push(ratatui::text::Line::default());
            }
        } else {
            // Fullscreen 模式跳过冗余 Inline Markdown 渲染，直接无开销落盘原文
            let full = self.turn.markdown.take_raw_and_clear();
            if !full.is_empty() {
                self.transcript
                    .push(TranscriptEntry::AssistantMarkdown { markdown: full });
            }
        }
    }

    pub(super) fn push_notice(&mut self, text: impl Into<String>, is_error: bool, width: u16) {
        self.push_transcript_and_scrollback(
            TranscriptEntry::Notice {
                text: text.into(),
                is_error,
            },
            width,
        );
    }

    pub(super) fn push_transcript_and_scrollback(&mut self, entry: TranscriptEntry, width: u16) {
        if let Some(w) = self.pending_md_flush_width.take() {
            self.flush_streaming_markdown_scrollback(w);
        }
        if self.emits_inline_scrollback() {
            let opts = self.md_opts();
            let lines = render_entry_compact_with_opts(
                &entry,
                width,
                &self.theme,
                self.show_live_thinking,
                opts,
            );
            self.pending_scrollback.extend(lines);
        }
        self.transcript.push(entry);
    }
}
