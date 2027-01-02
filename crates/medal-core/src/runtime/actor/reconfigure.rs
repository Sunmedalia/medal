//! 运行时模型和策略变更，显式分为 `Prepare → Persist → Apply` 三个阶段：
//! 1. **Prepare**（只读 `&self`）：校验状态、启动锁与审批器兼容性，合并会话放行并规划审计记录与事件。
//! 2. **Persist**（`&mut self`）：预留事件通道容量并写入审计日志；任何失败均不触碰内存状态。
//! 3. **Apply**（`&mut self`，不可失败）：原子提交内存配置、适配器与系统提示词，并发布已预留事件。

use std::sync::Arc;

use medal_protocol::{AgentEvent, CacheTtl, EntryPayload, PolicyMode, ThinkingConfig};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{PermitIterator, Sender};

use super::SessionActor;
use crate::approval::ApprovalRouter;
use crate::context::ContextBudget;
use crate::ports::{CompactionStrategy, ModelProvider};
use crate::{
    CoreError, ModelSwitchSpec, PolicyEngine, ReconfigureEvents, RuntimeReconfigSpec, ToolRegistry,
};

fn event_capacity_error(err: TrySendError<()>) -> CoreError {
    CoreError::Config {
        message: format!("cannot publish configuration change: {err}"),
    }
}

/// 启动期不可放松的安全锁（由 `reconfigure` 与实时设置共用，避免双路径规则漂移）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LaunchLocks {
    pub(super) read_only: bool,
    pub(super) sandbox_on: bool,
}

impl LaunchLocks {
    pub(super) fn validate_reconfigure(
        self,
        next_read_only: Option<bool>,
        next_mode: Option<PolicyMode>,
        next_sandbox: Option<(bool, bool)>,
    ) -> Result<(), CoreError> {
        if self.read_only
            && (next_read_only == Some(false) || next_mode.is_some_and(|m| m != PolicyMode::Plan))
        {
            return Err(CoreError::Config {
                message: "cannot change mode under --sandbox read-only".into(),
            });
        }
        if self.sandbox_on
            && (next_mode == Some(PolicyMode::Yolo)
                || next_sandbox.is_some_and(|(enabled, os_sandboxed)| !enabled || !os_sandboxed))
        {
            return Err(CoreError::Config {
                message: "cannot disable a locked OS sandbox".into(),
            });
        }
        Ok(())
    }

    pub(super) fn validate_live_mode(self, mode: PolicyMode) -> Result<(), CoreError> {
        if self.read_only && mode != PolicyMode::Plan {
            return Err(CoreError::Config {
                message: "cannot change mode under --sandbox read-only".to_owned(),
            });
        }
        if self.sandbox_on && mode == PolicyMode::Yolo {
            return Err(CoreError::Config {
                message: "cannot enable YOLO mode because OS sandbox is locked on".to_owned(),
            });
        }
        Ok(())
    }
}

/// 委托审批器要求启用 OS 沙箱且处于非绕过策略模式。
pub(super) const fn reviewer_conflicts_with(mode: PolicyMode, os_sandboxed: bool) -> bool {
    matches!(mode, PolicyMode::Yolo | PolicyMode::BypassApprovals) || !os_sandboxed
}

/// 三类配置变更场景对应的审计记录与事件发射策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuditPolicy {
    /// 正常切换 / 热重载：仅在模型、提供商或策略模式实际变化时落盘和通知。
    ChangesOnly,
    /// 分支恢复：对齐运行时适配器，不写入新审计记录，也不发射变更事件。
    Suppress,
    /// 兼容轻量 `ModelSwitchSpec`：始终记录并通知 `ModelChanged`。
    AlwaysModel,
}

struct AuditInput<'a> {
    previous_model: &'a str,
    previous_provider: Option<&'a str>,
    current_model: &'a str,
    requested_provider: Option<&'a str>,
    policy_mode_change: Option<(PolicyMode, PolicyMode)>,
    audit_policy: AuditPolicy,
}

#[derive(Debug, Clone, PartialEq)]
struct AuditPlan {
    next_provider: Option<String>,
    entry: Option<EntryPayload>,
    events: Vec<AgentEvent>,
}

/// 纯决策函数：解析最终 Provider，并决定审计节点与通知事件。
fn plan_audit(input: &AuditInput<'_>) -> AuditPlan {
    let model_changed = input.previous_model != input.current_model;
    let next_provider = if !model_changed && input.requested_provider.is_none() {
        input.previous_provider.map(str::to_owned)
    } else {
        input.requested_provider.map(str::to_owned)
    };
    let provider_changed = next_provider.as_deref() != input.previous_provider;

    match input.audit_policy {
        AuditPolicy::Suppress => AuditPlan {
            next_provider,
            entry: None,
            events: Vec::new(),
        },
        AuditPolicy::AlwaysModel => AuditPlan {
            entry: Some(EntryPayload::ModelChanged {
                previous: input.previous_model.to_owned(),
                current: input.current_model.to_owned(),
                provider: next_provider.clone(),
            }),
            events: vec![AgentEvent::ModelChanged {
                previous: input.previous_model.to_owned(),
                current: input.current_model.to_owned(),
            }],
            next_provider,
        },
        AuditPolicy::ChangesOnly => {
            let mut events = Vec::new();
            if model_changed {
                events.push(AgentEvent::ModelChanged {
                    previous: input.previous_model.to_owned(),
                    current: input.current_model.to_owned(),
                });
            }
            if let Some((previous, current)) = input.policy_mode_change {
                events.push(AgentEvent::PolicyModeChanged { previous, current });
            }
            let entry = match (model_changed || provider_changed, input.policy_mode_change) {
                (true, Some((previous_mode, current_mode))) => {
                    Some(EntryPayload::ModelAndPolicyChanged {
                        previous: input.previous_model.to_owned(),
                        current: input.current_model.to_owned(),
                        provider: next_provider.clone(),
                        previous_mode,
                        current_mode,
                    })
                }
                (true, None) => Some(EntryPayload::ModelChanged {
                    previous: input.previous_model.to_owned(),
                    current: input.current_model.to_owned(),
                    provider: next_provider.clone(),
                }),
                (false, Some((previous, current))) => {
                    Some(EntryPayload::PolicyModeChanged { previous, current })
                }
                (false, None) => None,
            };
            AuditPlan {
                next_provider,
                entry,
                events,
            }
        }
    }
}

enum PreparedPayload {
    Reconfigure {
        spec: Box<RuntimeReconfigSpec>,
        system_prompt: Option<String>,
    },
    SwitchModel(Box<ModelSwitchSpec>),
}

/// Phase 1 产出的已校验变更计划：不持有任何可变借用，可安全丢弃而不影响活跃状态。
struct PreparedUpdate {
    provider_id: Option<String>,
    payload: PreparedPayload,
    audit_entry: Option<EntryPayload>,
    events: Vec<AgentEvent>,
    delivery: ReconfigureEvents,
}

struct ModelCoreUpdate {
    model_id: String,
    provider_id: Option<String>,
    provider: Arc<dyn ModelProvider>,
    compactor: Arc<dyn CompactionStrategy>,
    budget: ContextBudget,
    max_tokens: u32,
    thinking: ThinkingConfig,
    cache_ttl: CacheTtl,
    registry: Option<Arc<ToolRegistry>>,
}

fn reserve_event_permits(
    tx: &Sender<AgentEvent>,
    delivery: ReconfigureEvents,
    count: usize,
) -> Result<Option<PermitIterator<'_, AgentEvent>>, CoreError> {
    if delivery == ReconfigureEvents::Inline || count == 0 {
        return Ok(None);
    }
    match tx.try_reserve_many(count) {
        Ok(permits) => Ok(Some(permits)),
        // 接收端已关闭时跳过广播（无订阅者不会产生背压死锁）。
        Err(TrySendError::Closed(())) => Ok(None),
        Err(err @ TrySendError::Full(())) => Err(event_capacity_error(err)),
    }
}

fn publish_events(
    permits: Option<PermitIterator<'_, AgentEvent>>,
    mut events: Vec<AgentEvent>,
    delivery: ReconfigureEvents,
) -> Vec<AgentEvent> {
    if let Some(permits) = permits {
        for (permit, event) in permits.zip(events.drain(..)) {
            permit.send(event);
        }
    }
    match delivery {
        ReconfigureEvents::Inline => events,
        ReconfigureEvents::Stream => Vec::new(),
    }
}

impl SessionActor {
    pub(super) const fn launch_locks(&self) -> LaunchLocks {
        LaunchLocks {
            read_only: self.config.read_only_locked,
            sandbox_on: self.config.sandbox_locked_on,
        }
    }

    pub(super) async fn handle_switch_model(
        &mut self,
        spec: ModelSwitchSpec,
    ) -> Result<(), CoreError> {
        let prepared = self.prepare_switch_model(spec)?;
        self.commit_prepared_update(prepared, None, None)
            .await
            .map(drop)
    }

    pub(super) async fn handle_reconfigure(
        &mut self,
        spec: RuntimeReconfigSpec,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
        write: Option<crate::RuntimeWrite>,
        guard: Option<crate::RuntimeGuard>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        let prepared = self
            .prepare_reconfigure(spec, delivery, system_prompt)
            .await?;
        self.commit_prepared_update(prepared, write, guard).await
    }

    // -------------------------------------------------------------------------
    // Phase 1: Prepare (read-only `&self`; all fallible checks and decisions)
    // -------------------------------------------------------------------------

    fn prepare_switch_model(&self, spec: ModelSwitchSpec) -> Result<PreparedUpdate, CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot switch model while a task is active".to_owned(),
            });
        }
        let audit = plan_audit(&AuditInput {
            previous_model: &self.config.model,
            previous_provider: self.config.provider.as_deref(),
            current_model: &spec.model_id,
            requested_provider: spec.provider_id.as_deref(),
            policy_mode_change: None,
            audit_policy: AuditPolicy::AlwaysModel,
        });
        Ok(PreparedUpdate {
            provider_id: audit.next_provider,
            payload: PreparedPayload::SwitchModel(Box::new(spec)),
            audit_entry: audit.entry,
            events: audit.events,
            delivery: ReconfigureEvents::Stream,
        })
    }

    async fn prepare_reconfigure(
        &self,
        mut spec: RuntimeReconfigSpec,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
    ) -> Result<PreparedUpdate, CoreError> {
        self.launch_locks().validate_reconfigure(
            spec.read_only_locked,
            spec.policy.as_ref().map(PolicyEngine::mode),
            spec.sandbox
                .as_ref()
                .map(|(sandbox, enabled)| (*enabled, sandbox.is_os_sandboxed())),
        )?;
        self.validate_reviewer_config(&spec).await?;
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot reconfigure runtime while a task is active".to_owned(),
            });
        }

        let policy_mode_change = self.prepare_policy(spec.policy.as_mut()).await;
        let audit_policy = if spec.record_audit_entries {
            AuditPolicy::ChangesOnly
        } else {
            AuditPolicy::Suppress
        };
        let audit = plan_audit(&AuditInput {
            previous_model: &self.config.model,
            previous_provider: self.config.provider.as_deref(),
            current_model: &spec.model_id,
            requested_provider: spec.provider_id.as_deref(),
            policy_mode_change,
            audit_policy,
        });
        Ok(PreparedUpdate {
            provider_id: audit.next_provider,
            payload: PreparedPayload::Reconfigure {
                spec: Box::new(spec),
                system_prompt,
            },
            audit_entry: audit.entry,
            events: audit.events,
            delivery,
        })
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
        if reviewer_conflicts_with(next_mode, next_os_sandboxed) {
            return Err(CoreError::Config {
                message: "switch to /approver human before disabling isolation or approvals".into(),
            });
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Phase 2 & 3: Persist (fallible) -> Apply (infallible in-memory commit)
    // -------------------------------------------------------------------------

    async fn commit_prepared_update(
        &mut self,
        prepared: PreparedUpdate,
        write: Option<crate::RuntimeWrite>,
        guard: Option<crate::RuntimeGuard>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        // 先预留全部通知容量，避免已写入审计却因前端等待确认而背压死锁。
        let tx = self.event_tx.clone();
        let permits = reserve_event_permits(&tx, prepared.delivery, prepared.events.len())?;

        // Phase 2: Persist。落盘失败时自动释放 permits，不修改任何内存状态。
        super::super::persistence::persist(write, async {
            if let Some(payload) = prepared.audit_entry {
                self.journal.append_payload(payload).await?;
            }

            Ok(())
        })
        .await?;
        // Phase 3: Apply。不可失败的内存提交与通知发送。
        let provider = match &prepared.payload {
            PreparedPayload::SwitchModel(spec) => &spec.provider,
            PreparedPayload::Reconfigure { spec, .. } => &spec.provider,
        };
        let change = if Arc::ptr_eq(&self.deps.provider, provider) {
            super::RuntimeChange::Adapters
        } else {
            super::RuntimeChange::Provider
        };
        self.apply_prepared_payload(prepared.provider_id, prepared.payload)
            .await;
        self.publish_runtime(change, guard).await;
        Ok(publish_events(permits, prepared.events, prepared.delivery))
    }

    async fn apply_prepared_payload(
        &mut self,
        provider_id: Option<String>,
        payload: PreparedPayload,
    ) {
        match payload {
            PreparedPayload::SwitchModel(spec) => {
                let spec = *spec;
                self.apply_model_core(ModelCoreUpdate {
                    model_id: spec.model_id,
                    provider_id,
                    provider: spec.provider,
                    compactor: spec.compactor,
                    budget: spec.budget,
                    max_tokens: spec.max_tokens,
                    thinking: spec.thinking,
                    cache_ttl: spec.cache_ttl,
                    registry: spec.registry,
                })
                .await;
            }
            PreparedPayload::Reconfigure {
                spec,
                system_prompt,
            } => {
                let spec = *spec;
                self.apply_limits(&spec);
                if let Some(next_policy) = spec.policy {
                    *self.policy.write().await = next_policy;
                    self.policy_revision
                        .send_modify(|rev| *rev = rev.wrapping_add(1));
                }
                self.apply_model_core(ModelCoreUpdate {
                    model_id: spec.model_id,
                    provider_id,
                    provider: spec.provider,
                    compactor: spec.compactor,
                    budget: spec.budget,
                    max_tokens: spec.max_tokens,
                    thinking: spec.thinking,
                    cache_ttl: spec.cache_ttl,
                    registry: spec.registry,
                })
                .await;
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
            }
        }
        self.invalidate_usage_anchor().await;
    }

    async fn apply_model_core(&mut self, update: ModelCoreUpdate) {
        self.config.model.clone_from(&update.model_id);
        self.config.provider = update.provider_id;
        self.config.budget = update.budget;
        self.config.projection.model_override = Some(update.model_id);
        self.config.projection.max_tokens = update.max_tokens;
        self.config.projection.thinking = update.thinking.clone();
        self.initial_thinking = update.thinking.clone();
        *self.thinking.write().await = update.thinking;
        self.config.projection.cache_ttl = update.cache_ttl;
        self.deps.provider = update.provider;
        self.deps.compactor = update.compactor;
        if let Some(registry) = update.registry {
            self.deps.registry = registry;
        }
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

    async fn apply_reviewer(&mut self, router: Option<ApprovalRouter>) {
        let changed = router.as_ref().map(|r| r.provider.name())
            != self.approvals.router.as_ref().map(|r| r.provider.name());
        if changed {
            self.policy.write().await.clear_session_approvals();
        }
        self.approvals.router = router;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_plan_records_normal_switches_and_reloads() {
        // 1. 正常同时切换模型与策略模式 -> 单条联合记录 + 两条通知事件
        let combined = plan_audit(&AuditInput {
            previous_model: "model-a",
            previous_provider: Some("anthropic"),
            current_model: "model-b",
            requested_provider: Some("openai"),
            policy_mode_change: Some((PolicyMode::Standard, PolicyMode::Plan)),
            audit_policy: AuditPolicy::ChangesOnly,
        });
        assert_eq!(combined.next_provider.as_deref(), Some("openai"));
        assert_eq!(
            combined.entry,
            Some(EntryPayload::ModelAndPolicyChanged {
                previous: "model-a".into(),
                current: "model-b".into(),
                provider: Some("openai".into()),
                previous_mode: PolicyMode::Standard,
                current_mode: PolicyMode::Plan,
            })
        );
        assert_eq!(
            combined.events,
            vec![
                AgentEvent::ModelChanged {
                    previous: "model-a".into(),
                    current: "model-b".into(),
                },
                AgentEvent::PolicyModeChanged {
                    previous: PolicyMode::Standard,
                    current: PolicyMode::Plan,
                },
            ]
        );

        // 2. 热重载：同模型且未指定 provider -> 继承原 provider，无审计、无事件
        let noop_reload = plan_audit(&AuditInput {
            previous_model: "model-a",
            previous_provider: Some("anthropic"),
            current_model: "model-a",
            requested_provider: None,
            policy_mode_change: None,
            audit_policy: AuditPolicy::ChangesOnly,
        });
        assert_eq!(noop_reload.next_provider.as_deref(), Some("anthropic"));
        assert_eq!(noop_reload.entry, None);
        assert_eq!(noop_reload.events.len(), 0);

        // 3. 热重载：同名模型切换 provider + 切换策略 -> 联合审计记录，仅发 PolicyModeChanged 事件
        let provider_and_mode = plan_audit(&AuditInput {
            previous_model: "shared-model",
            previous_provider: Some("openai"),
            current_model: "shared-model",
            requested_provider: Some("openrouter"),
            policy_mode_change: Some((PolicyMode::Standard, PolicyMode::AutoEdit)),
            audit_policy: AuditPolicy::ChangesOnly,
        });
        assert_eq!(
            provider_and_mode.next_provider.as_deref(),
            Some("openrouter")
        );
        assert_eq!(
            provider_and_mode.entry,
            Some(EntryPayload::ModelAndPolicyChanged {
                previous: "shared-model".into(),
                current: "shared-model".into(),
                provider: Some("openrouter".into()),
                previous_mode: PolicyMode::Standard,
                current_mode: PolicyMode::AutoEdit,
            })
        );
        assert_eq!(
            provider_and_mode.events,
            vec![AgentEvent::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::AutoEdit,
            }]
        );
    }

    #[test]
    fn audit_plan_handles_branch_restore_and_compat_switch() {
        // 分支恢复：换模型并省略 provider -> 清理旧 provider，不写审计也不发事件
        let restore = plan_audit(&AuditInput {
            previous_model: "model-a",
            previous_provider: Some("anthropic"),
            current_model: "model-b",
            requested_provider: None,
            policy_mode_change: Some((PolicyMode::Standard, PolicyMode::Plan)),
            audit_policy: AuditPolicy::Suppress,
        });
        assert_eq!(restore.next_provider, None);
        assert_eq!(restore.entry, None);
        assert_eq!(restore.events.len(), 0);

        // 兼容轻量 ModelSwitchSpec：同模型也始终记录并通知 ModelChanged，且继承原 provider
        let compat_switch = plan_audit(&AuditInput {
            previous_model: "model-a",
            previous_provider: Some("anthropic"),
            current_model: "model-a",
            requested_provider: None,
            policy_mode_change: None,
            audit_policy: AuditPolicy::AlwaysModel,
        });
        assert_eq!(compat_switch.next_provider.as_deref(), Some("anthropic"));
        assert_eq!(
            compat_switch.entry,
            Some(EntryPayload::ModelChanged {
                previous: "model-a".into(),
                current: "model-a".into(),
                provider: Some("anthropic".into()),
            })
        );
        assert_eq!(
            compat_switch.events,
            vec![AgentEvent::ModelChanged {
                previous: "model-a".into(),
                current: "model-a".into(),
            }]
        );
    }

    #[test]
    fn launch_locks_and_reviewer_conflicts_enforce_security_invariants() {
        let locked = LaunchLocks {
            read_only: true,
            sandbox_on: true,
        };
        assert!(
            locked
                .validate_reconfigure(Some(true), Some(PolicyMode::Plan), Some((true, true)))
                .is_ok()
        );
        assert!(
            locked
                .validate_reconfigure(Some(false), Some(PolicyMode::Plan), None)
                .is_err()
        );
        assert!(
            locked
                .validate_reconfigure(None, Some(PolicyMode::Standard), None)
                .is_err()
        );
        assert!(
            locked
                .validate_reconfigure(None, Some(PolicyMode::Yolo), None)
                .is_err()
        );
        assert!(
            locked
                .validate_reconfigure(None, None, Some((false, true)))
                .is_err()
        );
        assert!(
            locked
                .validate_reconfigure(None, None, Some((true, false)))
                .is_err()
        );

        assert!(locked.validate_live_mode(PolicyMode::Plan).is_ok());
        assert!(locked.validate_live_mode(PolicyMode::Standard).is_err());
        let sandbox_only = LaunchLocks {
            read_only: false,
            sandbox_on: true,
        };
        assert!(
            sandbox_only
                .validate_live_mode(PolicyMode::AutoEdit)
                .is_ok()
        );
        assert!(sandbox_only.validate_live_mode(PolicyMode::Yolo).is_err());

        assert!(!reviewer_conflicts_with(PolicyMode::Standard, true));
        assert!(!reviewer_conflicts_with(PolicyMode::Plan, true));
        assert!(!reviewer_conflicts_with(PolicyMode::AutoEdit, true));
        assert!(reviewer_conflicts_with(PolicyMode::Standard, false));
        assert!(reviewer_conflicts_with(PolicyMode::BypassApprovals, true));
        assert!(reviewer_conflicts_with(PolicyMode::Yolo, true));
    }
}
