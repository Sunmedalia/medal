use super::reconfigure::reviewer_conflicts_with;
use super::{
    ActiveTask, AgentEvent, CoreError, EntryPayload, ErrorCode, LiveSetting, PolicyMode,
    SessionActor, ThinkingConfig, map_error_code,
};

enum PreparedSettingTarget {
    PolicyMode {
        previous: PolicyMode,
        current: PolicyMode,
    },
    Thinking(ThinkingConfig),
}

struct PreparedSetting {
    defer: bool,
    audit_entry: EntryPayload,
    event: AgentEvent,
    target: PreparedSettingTarget,
}

impl SessionActor {
    pub(super) async fn set_reviewer(
        &mut self,
        router: Option<crate::approval::ApprovalRouter>,
        write: Option<crate::RuntimeWrite>,
    ) -> Result<(), CoreError> {
        if self.active_task.is_some() || self.config.is_subagent {
            return Err(CoreError::Config {
                message: "reviewers can only change between top-level turns".into(),
            });
        }
        let mut policy = self.policy.write().await;
        let os_sandboxed = self.config.sandbox_enabled && self.deps.sandbox.is_os_sandboxed();
        if router.is_some() && reviewer_conflicts_with(policy.mode(), os_sandboxed) {
            return Err(CoreError::Config {
                message:
                    "delegated approval requires OS isolation and standard, auto-edit or plan mode"
                        .into(),
            });
        }
        super::super::persistence::persist(write, async { Ok(()) }).await?;
        policy.clear_session_approvals();
        self.approvals.router = router;
        drop(policy);
        self.publish_runtime(super::RuntimeChange::Adapters, None)
            .await;
        Ok(())
    }

    pub(super) async fn flush_deferred_config_entries(&mut self, non_blocking_events: bool) {
        if let Some((previous, current)) = self.pending_policy_mode.take()
            && previous != current
            && let Err(err) = self
                .journal
                .append_payload(EntryPayload::PolicyModeChanged { previous, current })
                .await
        {
            self.emit_error_mode(
                None,
                ErrorCode::Store,
                format!("failed to persist deferred policy mode change: {err}"),
                true,
                non_blocking_events,
            )
            .await;
        }
        if let Some(thinking) = self.pending_thinking.take()
            && let Err(err) = self
                .journal
                .append_payload(EntryPayload::ThinkingChanged { thinking })
                .await
        {
            self.emit_error_mode(
                None,
                ErrorCode::Store,
                format!("failed to persist deferred thinking config change: {err}"),
                true,
                non_blocking_events,
            )
            .await;
        }
        if let Some(title) = self.pending_rename.take() {
            match self
                .journal
                .append_payload(EntryPayload::SessionRenamed {
                    title: title.clone(),
                })
                .await
            {
                Ok(_) => {
                    let evt = AgentEvent::SessionRenamed { title };
                    if non_blocking_events {
                        let _ = self.event_tx.try_send(evt);
                    } else {
                        let _ = self.event_tx.send(evt).await;
                    }
                }
                Err(err) => {
                    self.emit_error_mode(
                        None,
                        ErrorCode::Store,
                        format!("failed to persist deferred session title: {err}"),
                        true,
                        non_blocking_events,
                    )
                    .await;
                }
            }
        }
        // 回合结束后检查：若首轮未成功落盘任何 UserMessage（例如被 before_turn 钩子阻断），
        // 丢弃自动标题并复位 auto_title_triggered，以便下次真正首轮消息仍能生成标题。
        let (has_title, has_user_msg) = self
            .journal
            .with_state(|state| (state.title().is_some(), state.user_turn_count() != 0))
            .await;
        if !has_user_msg {
            self.pending_auto_rename = None;
            if let Some(tok) = self.auto_title_cancel.take() {
                tok.cancel();
            }
            self.auto_title_triggered = false;
        } else if !has_title
            && let Some(title) = self.pending_auto_rename.take()
            && self
                .journal
                .append_payload(EntryPayload::SessionRenamed {
                    title: title.clone(),
                })
                .await
                .is_ok()
        {
            let evt = AgentEvent::SessionRenamed { title };
            if non_blocking_events {
                let _ = self.event_tx.try_send(evt);
            } else {
                let _ = self.event_tx.send(evt).await;
            }
        }
    }

    pub(super) async fn publish_setting(&mut self, setting: LiveSetting) {
        match self.apply_setting(setting, None).await {
            Ok(event) => {
                let _ = self.event_tx.send(event).await;
            }
            Err(err) => {
                self.emit_error(None, map_error_code(&err), err.to_string(), true)
                    .await;
            }
        }
    }

    pub(super) async fn apply_setting(
        &mut self,
        setting: LiveSetting,
        write: Option<crate::RuntimeWrite>,
    ) -> Result<AgentEvent, CoreError> {
        let prepared = self.prepare_live_setting(setting).await?;
        // Durable edits require immediate audit acknowledgement. A turn may
        // still accept live-only changes, whose audit is deferred to turn end.
        if prepared.defer && write.is_some() {
            return Err(CoreError::Config {
                message: "cannot save settings while a turn is active".into(),
            });
        }
        self.commit_live_setting(prepared, write).await
    }

    async fn prepare_live_setting(
        &self,
        setting: LiveSetting,
    ) -> Result<PreparedSetting, CoreError> {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return Err(CoreError::Config {
                message: "cannot change settings while compaction is active".to_owned(),
            });
        }
        let defer = matches!(self.active_task, Some(ActiveTask::Turn(_)));
        match setting {
            LiveSetting::PolicyMode(mode) => {
                if self.approvals.router.is_some()
                    && matches!(mode, PolicyMode::Yolo | PolicyMode::BypassApprovals)
                {
                    return Err(CoreError::Config {
                        message: "switch to /approver human before bypassing approvals".into(),
                    });
                }
                self.launch_locks().validate_live_mode(mode)?;
                let previous = self.policy.read().await.mode();
                Ok(PreparedSetting {
                    defer,
                    audit_entry: EntryPayload::PolicyModeChanged {
                        previous,
                        current: mode,
                    },
                    event: AgentEvent::PolicyModeChanged {
                        previous,
                        current: mode,
                    },
                    target: PreparedSettingTarget::PolicyMode {
                        previous,
                        current: mode,
                    },
                })
            }
            LiveSetting::Thinking(thinking) => Ok(PreparedSetting {
                defer,
                audit_entry: EntryPayload::ThinkingChanged {
                    thinking: thinking.clone(),
                },
                event: AgentEvent::ThinkingChanged {
                    thinking: thinking.clone(),
                },
                target: PreparedSettingTarget::Thinking(thinking),
            }),
        }
    }

    async fn commit_live_setting(
        &mut self,
        prepared: PreparedSetting,
        write: Option<crate::RuntimeWrite>,
    ) -> Result<AgentEvent, CoreError> {
        super::super::persistence::persist(write, async {
            if !prepared.defer {
                self.journal.append_payload(prepared.audit_entry).await?;
            }
            Ok(())
        })
        .await?;
        self.apply_prepared_setting(prepared.defer, prepared.target)
            .await;
        self.publish_runtime(super::RuntimeChange::Live, None).await;
        Ok(prepared.event)
    }

    async fn apply_prepared_setting(&mut self, defer: bool, target: PreparedSettingTarget) {
        match target {
            PreparedSettingTarget::PolicyMode { previous, current } => {
                if defer {
                    match &mut self.pending_policy_mode {
                        Some((_, cur)) => *cur = current,
                        None => self.pending_policy_mode = Some((previous, current)),
                    }
                }
                self.policy.write().await.set_mode(current);
                self.policy_revision
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
            }
            PreparedSettingTarget::Thinking(thinking) => {
                if defer {
                    self.pending_thinking = Some(thinking.clone());
                }
                self.config.projection.thinking = thinking.clone();
                *self.thinking.write().await = thinking;
            }
        }
        self.invalidate_usage_anchor().await;
    }

    pub(super) async fn handle_update_system_prompt(
        &mut self,
        system_prompt: String,
    ) -> Result<(), CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot update system prompt while a task is active".to_owned(),
            });
        }
        self.install_system_prompt(system_prompt);
        self.publish_runtime(super::RuntimeChange::Adapters, None)
            .await;
        self.invalidate_usage_anchor().await;
        Ok(())
    }

    pub(super) fn install_system_prompt(&mut self, system_prompt: String) {
        self.config.system_prompt.clone_from(&system_prompt);
        self.config.projection.system_prompt_override = Some(system_prompt);
        // 调用方已传入完整组合后的系统提示词（含 append_system_prompt 与 memory），
        // 清空残留 suffix 避免恢复会话（ResumePrompt::Append）重载记忆时重复拼接。
        self.config.projection.system_prompt_suffix = None;
    }
}
