//! 运行时模型和策略变更。在写入审计记录前完成所有可失败的准备工作。
use super::SessionActor;
use crate::{CoreError, ModelSwitchSpec, PolicyEngine, ReconfigureEvents, RuntimeReconfigSpec};
use medal_protocol::{AgentEvent, EntryPayload, PolicyMode};
use tokio::sync::mpsc::error::TrySendError;

fn event_capacity_error(err: TrySendError<()>) -> CoreError {
    CoreError::Config {
        message: format!("cannot publish configuration change: {err}"),
    }
}

impl SessionActor {
    pub(super) async fn handle_switch_model(
        &mut self,
        spec: ModelSwitchSpec,
    ) -> Result<(), CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot switch model while a task is active".to_owned(),
            });
        }
        let tx = self.event_tx.clone();
        let permit = match tx.try_reserve() {
            Ok(permit) => Some(permit),
            Err(TrySendError::Closed(())) => None,
            Err(err @ TrySendError::Full(())) => return Err(event_capacity_error(err)),
        };
        let previous = self.config.model.clone();
        let current = spec.model_id.clone();
        let next_provider_id = if spec.model_id == self.config.model {
            spec.provider_id
                .clone()
                .or_else(|| self.config.provider.clone())
        } else {
            spec.provider_id.clone()
        };

        self.journal
            .append_payload(EntryPayload::ModelChanged {
                previous: previous.clone(),
                current: current.clone(),
                provider: next_provider_id.clone(),
            })
            .await?;

        self.config.model.clone_from(&spec.model_id);
        self.config.provider = next_provider_id;
        self.config.budget = spec.budget;
        self.config.projection.model_override = Some(spec.model_id);
        self.config.projection.max_tokens = spec.max_tokens;
        self.config.projection.thinking = spec.thinking.clone();
        self.initial_thinking = spec.thinking.clone();
        *self.thinking.write().await = spec.thinking;
        self.config.projection.cache_ttl = spec.cache_ttl;
        self.deps.provider = spec.provider;
        self.deps.compactor = spec.compactor;
        if let Some(registry) = spec.registry {
            self.deps.registry = registry;
        }
        self.invalidate_usage_anchor().await;

        if let Some(permit) = permit {
            permit.send(AgentEvent::ModelChanged { previous, current });
        }
        Ok(())
    }

    fn apply_limits(&mut self, spec: &RuntimeReconfigSpec) {
        self.config.max_turn_steps = spec.max_turn_steps.filter(|&n| n > 0);
        if let Some(max_turn_duration) = spec.max_turn_duration {
            self.config.max_turn_duration = max_turn_duration.filter(|d| !d.is_zero());
        }
        if let Some(retries) = spec.max_provider_retries {
            self.config.max_provider_retries = retries;
        }
        if let Some(continuations) = spec.max_token_continuations {
            self.config.max_token_continuations = continuations;
        }
        if let Some(nudges) = spec.max_todo_closure_nudges {
            self.config.max_todo_closure_nudges = nudges;
        }
        if let Some(warn) = spec.doom_loop_warn_threshold {
            self.config.doom_loop_warn_threshold = warn;
        }
        if let Some(brk) = spec.doom_loop_break_threshold {
            self.config.doom_loop_break_threshold = brk;
        }
        if let Some(warn) = spec.no_progress_warn_threshold {
            self.config.no_progress_warn_threshold = warn;
        }
        if let Some(brk) = spec.no_progress_break_threshold {
            self.config.no_progress_break_threshold = brk;
        }
        if let Some(max_err_steps) = spec.max_consecutive_error_steps {
            self.config.max_consecutive_error_steps = max_err_steps;
        }
        if let Some(synth) = spec.synthesize_on_max_steps {
            self.config.synthesize_on_max_steps = synth;
        }
        if let Some(v) = spec.restore_mode_on_fork {
            self.config.restore_mode_on_fork = v;
        }
        if let Some(v) = spec.restore_bypass_modes_on_fork {
            self.config.restore_bypass_modes_on_fork = v;
        }
        if let Some(v) = spec.read_only_locked {
            self.config.read_only_locked = v;
        }
        if let Some(v) = spec.lock_model_on_fork {
            self.config.lock_model_on_fork = v;
        }
        if let Some(v) = spec.lock_thinking_on_fork {
            self.config.lock_thinking_on_fork = v;
        }
    }

    async fn prepare_policy(
        &self,
        policy: Option<&mut PolicyEngine>,
    ) -> Option<(PolicyMode, PolicyMode)> {
        let next_policy = policy?;
        let (prev_mode, approved_tools, approved_patterns) = {
            let guard = self.policy.read().await;
            (
                guard.mode(),
                guard.session_approved_tools().clone(),
                guard.session_approved_patterns().clone(),
            )
        };
        let next_mode = next_policy.mode();
        for tool_name in approved_tools {
            next_policy.approve_for_session(tool_name);
        }
        for (tool_name, patterns) in approved_patterns {
            for pattern in patterns {
                let _ = next_policy.approve_pattern_for_session(tool_name.clone(), pattern);
            }
        }
        (next_mode != prev_mode).then_some((prev_mode, next_mode))
    }

    async fn validate_reviewer_config(&self, spec: &RuntimeReconfigSpec) -> Result<(), CoreError> {
        if spec.reviewer.as_ref().is_some_and(Option::is_some) && self.config.is_subagent {
            return Err(CoreError::Config {
                message: "reviewers can only change between top-level turns".into(),
            });
        }
        let next_has_reviewer = spec
            .reviewer
            .as_ref()
            .map_or(self.approvals.router.is_some(), Option::is_some);
        if !next_has_reviewer {
            return Ok(());
        }
        let next_mode = match &spec.policy {
            Some(policy) => policy.mode(),
            None => self.policy.read().await.mode(),
        };
        let next_os_sandboxed = match &spec.sandbox {
            Some((sandbox, enabled)) => *enabled && sandbox.is_os_sandboxed(),
            None => self.config.sandbox_enabled && self.deps.sandbox.is_os_sandboxed(),
        };
        if matches!(next_mode, PolicyMode::Yolo | PolicyMode::BypassApprovals) || !next_os_sandboxed
        {
            return Err(CoreError::Config {
                message: "switch to /approver human before disabling isolation or approvals".into(),
            });
        }
        Ok(())
    }

    async fn apply_reviewer(&mut self, router: Option<crate::approval::ApprovalRouter>) {
        let changed = router.as_ref().map(|r| r.provider.name())
            != self.approvals.router.as_ref().map(|r| r.provider.name());
        if changed {
            self.policy.write().await.clear_session_approvals();
        }
        self.approvals.router = router;
    }

    fn validate_launch_locks(&self, spec: &RuntimeReconfigSpec) -> Result<(), CoreError> {
        let mode = spec.policy.as_ref().map(PolicyEngine::mode);
        if self.config.read_only_locked
            && (spec.read_only_locked == Some(false) || mode.is_some_and(|m| m != PolicyMode::Plan))
        {
            return Err(CoreError::Config {
                message: "cannot change mode under --sandbox read-only".into(),
            });
        }
        if self.config.sandbox_locked_on
            && (mode == Some(PolicyMode::Yolo)
                || spec
                    .sandbox
                    .as_ref()
                    .is_some_and(|(sandbox, enabled)| !enabled || !sandbox.is_os_sandboxed()))
        {
            return Err(CoreError::Config {
                message: "cannot disable a locked OS sandbox".into(),
            });
        }
        Ok(())
    }

    pub(super) async fn handle_reconfigure(
        &mut self,
        mut spec: RuntimeReconfigSpec,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        self.validate_launch_locks(&spec)?;
        self.validate_reviewer_config(&spec).await?;
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot reconfigure runtime while a task is active".to_owned(),
            });
        }

        let previous_model = self.config.model.clone();
        let current_model = spec.model_id.clone();
        let model_changed = previous_model != current_model;
        if !model_changed && spec.provider_id.is_none() {
            spec.provider_id.clone_from(&self.config.provider);
        }
        let provider_changed = spec.provider_id != self.config.provider;
        let policy_mode_change = self.prepare_policy(spec.policy.as_mut()).await;

        let mut events = Vec::new();
        if spec.record_audit_entries {
            if model_changed {
                events.push(AgentEvent::ModelChanged {
                    previous: previous_model.clone(),
                    current: current_model.clone(),
                });
            }
            if let Some((previous, current)) = policy_mode_change {
                events.push(AgentEvent::PolicyModeChanged { previous, current });
            }
        }
        // 先保留全部通知容量，避免已提交却因前端等待确认而相互阻塞。
        // 若事件接收端已关闭，则跳过广播（无订阅者不会产生背压死锁）。
        let tx = self.event_tx.clone();
        let permits = if delivery == ReconfigureEvents::Inline || events.is_empty() {
            None
        } else {
            match tx.try_reserve_many(events.len()) {
                Ok(permits) => Some(permits),
                Err(TrySendError::Closed(())) => None,
                Err(err @ TrySendError::Full(())) => return Err(event_capacity_error(err)),
            }
        };
        if spec.record_audit_entries {
            let change = match (model_changed || provider_changed, policy_mode_change) {
                (true, Some((previous_mode, current_mode))) => {
                    Some(EntryPayload::ModelAndPolicyChanged {
                        previous: previous_model,
                        current: current_model,
                        provider: spec.provider_id.clone(),
                        previous_mode,
                        current_mode,
                    })
                }
                (true, None) => Some(EntryPayload::ModelChanged {
                    previous: previous_model,
                    current: current_model,
                    provider: spec.provider_id.clone(),
                }),
                (false, Some((previous, current))) => {
                    Some(EntryPayload::PolicyModeChanged { previous, current })
                }
                (false, None) => None,
            };
            if let Some(payload) = change {
                self.journal.append_payload(payload).await?;
            }
        }
        self.install_runtime(spec, system_prompt).await;

        if let Some(permits) = permits {
            for (permit, event) in permits.zip(events.drain(..)) {
                permit.send(event);
            }
        }
        match delivery {
            ReconfigureEvents::Inline => Ok(events),
            ReconfigureEvents::Stream => Ok(Vec::new()),
        }
    }

    // All fallible checks and audit writes must finish before replacing live state.
    async fn install_runtime(&mut self, spec: RuntimeReconfigSpec, system_prompt: Option<String>) {
        self.apply_limits(&spec);
        if let Some(next_policy) = spec.policy {
            *self.policy.write().await = next_policy;
        }

        self.config.model.clone_from(&spec.model_id);
        self.config.provider = spec.provider_id;
        self.config.budget = spec.budget;
        self.config.projection.model_override = Some(spec.model_id);
        self.config.projection.max_tokens = spec.max_tokens;
        self.config.projection.thinking = spec.thinking.clone();
        self.initial_thinking = spec.thinking.clone();
        *self.thinking.write().await = spec.thinking;
        self.config.projection.cache_ttl = spec.cache_ttl;
        self.deps.provider = spec.provider;
        self.deps.compactor = spec.compactor;
        if let Some(registry) = spec.registry {
            self.deps.registry = registry;
        }
        if let Some((sandbox, sandbox_enabled)) = spec.sandbox {
            self.deps.sandbox = sandbox;
            self.config.sandbox_enabled = sandbox_enabled;
        }
        if let Some(router) = spec.reviewer {
            self.apply_reviewer(router).await;
        }
        if let Some(prompt) = system_prompt {
            self.install_system_prompt(prompt);
        }
        self.invalidate_usage_anchor().await;
    }
}
