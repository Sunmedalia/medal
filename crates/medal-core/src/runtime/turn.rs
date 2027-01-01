//! 单轮 Turn 推理执行器（`TurnRunner`）：模型流式调用、中断重试、护栏与渐进式溢出自恢复。

mod compaction;
mod finalize;
mod model_call;
mod progress;
mod step;
mod tools;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, ContentBlock, EntryId, EntryPayload, ErrorCode, StopReason, ThinkingConfig,
    TokenUsage, TurnId,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::context::TokenEstimator;
use crate::error::{CoreError, ProviderError};
use crate::pipeline::ToolPipeline;
use crate::ports::{CompactionStrategy, Hook, ModelProvider};

use super::actor::SessionActor;
use super::compaction_plan::map_error_code;
use super::config::RuntimeConfig;
use super::guardrails::{DoomLoopDetector, GuardrailVerdict};
use super::journal::SessionJournal;
use finalize::{apply_step_reminders, push_nudge};
use progress::{Continuation, TurnProgress};
use step::{CompletedStep, StepExecution, StepPlan};

enum StepAction {
    Continue,
    Stop(StopReason),
    TimeLimit,
    Truncated,
    Guardrail(String),
}

const MAX_PAUSE_TURNS: usize = 5;
const MAX_EMPTY_RECOVERIES: usize = 2;
const MAX_TOTAL_EMPTY_RECOVERIES: usize = 4;
const COUNTDOWN_WARN_REMAINING_STEPS: usize = 3;

// =============================================================================
// 3. 单轮 Turn 推理与工具调度循环（TurnRunner）
// =============================================================================

pub(super) struct TurnRunner {
    pub(super) config: RuntimeConfig,
    pub(super) provider: Arc<dyn ModelProvider>,
    pub(super) compactor: Arc<dyn CompactionStrategy>,
    pub(super) estimator: Arc<dyn TokenEstimator>,
    pub(super) journal: SessionJournal,
    pipeline: ToolPipeline,
    thinking: Arc<RwLock<ThinkingConfig>>,
    usage_anchor_after: Arc<RwLock<Option<EntryId>>>,
    pub(super) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(super) steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    pub(super) event_tx: mpsc::Sender<AgentEvent>,
    pub(super) cancel: CancellationToken,
}

impl TurnRunner {
    pub(super) fn from_actor(actor: &SessionActor, cancel: CancellationToken) -> Self {
        let pipeline = ToolPipeline {
            user_intent: String::new(),
            recent_tools: Vec::new(),
            session_id: actor.journal.session_id,
            workspace_root: actor.config.workspace_root.clone(),
            is_subagent: actor.config.is_subagent,
            allow_user_questions: actor.config.allow_user_questions,
            sandbox_enabled: actor.config.sandbox_enabled,
            read_only_locked: actor.config.read_only_locked,
            default_tool_timeout: actor.config.default_tool_timeout,
            truncation: actor.config.truncation.clone(),
            max_batch_inline_bytes: actor.config.max_batch_inline_bytes,
            registry: Arc::clone(&actor.deps.registry),
            sandbox: Arc::clone(&actor.deps.sandbox),
            policy: Arc::clone(&actor.policy),
            policy_revision: Arc::clone(&actor.policy_revision),
            hooks: Arc::clone(&actor.hooks),
            approvals: actor.approvals.clone(),
            questions: actor.questions.clone(),
            event_tx: actor.event_tx.clone(),
        };

        Self {
            config: actor.config.clone(),
            provider: Arc::clone(&actor.deps.provider),
            compactor: Arc::clone(&actor.deps.compactor),
            estimator: Arc::clone(&actor.deps.estimator),
            journal: actor.journal.clone(),
            pipeline,
            thinking: Arc::clone(&actor.thinking),
            usage_anchor_after: Arc::clone(&actor.usage_anchor_after),
            hooks: Arc::clone(&actor.hooks),
            steer_queue: Arc::clone(&actor.steer_queue),
            event_tx: actor.event_tx.clone(),
            cancel,
        }
    }

    pub(super) async fn execute(
        mut self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        if self.pipeline.approvals.router.is_some() {
            self.pipeline.user_intent = initial_prompt
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        let session_id = self.journal.session_id;
        let span = tracing::info_span!("turn", session_id = %session_id, turn_id = %turn_id);

        async move {
            let _ = self
                .event_tx
                .send(AgentEvent::TurnStarted { turn_id })
                .await;

            let (total_usage, stop_reason) = self.run_loop(turn_id, initial_prompt).await;
            self.run_after_turn_hooks(turn_id, total_usage, stop_reason)
                .await;

            (total_usage, stop_reason)
        }
        .instrument(span)
        .await
    }

    async fn run_loop(
        &mut self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        let mut total_usage = TokenUsage::default();
        if !self.run_before_turn_hooks(turn_id).await {
            return (total_usage, StopReason::Failed);
        }

        let turn_start = match self
            .journal
            .append_payload(EntryPayload::UserMessage {
                content: initial_prompt,
            })
            .await
        {
            Ok(id) => id,
            Err(err) => {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return (total_usage, StopReason::Failed);
            }
        };

        let turn_started_at = tokio::time::Instant::now();
        let mut progress = TurnProgress::default();
        let mut doom_detector = DoomLoopDetector::new(
            self.config.doom_loop_warn_threshold,
            self.config.doom_loop_break_threshold,
            self.config.no_progress_warn_threshold,
            self.config.no_progress_break_threshold,
            self.config.max_consecutive_error_steps,
        );

        loop {
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            let plan = match progress.plan(&self.config, turn_started_at.elapsed()) {
                Ok(plan) => plan,
                Err(reason) => {
                    return self
                        .finish_with_budget_exhausted(turn_id, turn_start, total_usage, reason)
                        .await;
                }
            };
            let action = match self
                .run_single_step_bounded(turn_id, turn_start, &plan)
                .await
            {
                StepExecution::Completed(Ok(step)) => {
                    total_usage.accumulate(&step.usage);
                    if step.tool_calls.is_empty() {
                        self.finish_response(turn_id, step, &plan, &mut progress)
                            .await
                    } else {
                        self.run_tool_step(
                            turn_id,
                            turn_started_at,
                            step,
                            &mut progress,
                            &mut doom_detector,
                            &mut total_usage,
                        )
                        .await
                    }
                }
                StepExecution::TimedOut => {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::ModelStepReset {
                            turn_id,
                            reason: "turn duration limit reached mid-stream".to_owned(),
                        })
                        .await;
                    StepAction::TimeLimit
                }
                StepExecution::Completed(Err(
                    CoreError::Cancelled | CoreError::Provider(ProviderError::Cancelled),
                )) => StepAction::Stop(StopReason::Cancelled),
                StepExecution::Completed(Err(err)) => {
                    self.emit_turn_error(turn_id, map_error_code(&err), err.to_string())
                        .await;
                    StepAction::Stop(StopReason::Failed)
                }
            };
            if let Some(result) = self
                .finalize_step(turn_id, turn_start, total_usage, action)
                .await
            {
                return result;
            }
        }
    }

    async fn append_steered_messages(
        &mut self,
        turn_id: TurnId,
        steered: Vec<Vec<ContentBlock>>,
    ) -> bool {
        for content in steered {
            if self.pipeline.approvals.router.is_some() {
                for block in &content {
                    if let ContentBlock::Text { text } = block {
                        self.pipeline.user_intent.push('\n');
                        self.pipeline.user_intent.push_str(text);
                    }
                }
            }
            if let Err(err) = self
                .journal
                .append_payload(EntryPayload::UserMessage { content })
                .await
            {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return false;
            }
        }
        true
    }

    async fn drain_steer_messages(&self) -> Vec<Vec<ContentBlock>> {
        let mut queue = self.steer_queue.lock().await;
        queue.drain(..).collect()
    }

    async fn emit_turn_error(&self, turn_id: TurnId, code: ErrorCode, message: String) {
        let _ = self
            .event_tx
            .send(AgentEvent::Error {
                turn_id: Some(turn_id),
                code,
                message,
                recoverable: true,
            })
            .await;
    }
}
