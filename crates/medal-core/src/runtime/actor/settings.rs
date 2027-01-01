use super::{
    ActiveTask, AgentEvent, CoreError, EntryPayload, ErrorCode, LiveSetting, PolicyMode,
    SessionActor, map_error_code,
};
impl SessionActor {
    pub(super) async fn set_reviewer(
        &mut self,
        router: Option<crate::approval::ApprovalRouter>,
    ) -> Result<(), CoreError> {
        if self.active_task.is_some() || self.config.is_subagent {
            return Err(CoreError::Config {
                message: "reviewers can only change between top-level turns".into(),
            });
        }
        let mut policy = self.policy.write().await;
        if router.is_some()
            && (!self.config.sandbox_enabled
                || !self.deps.sandbox.is_os_sandboxed()
                || matches!(
                    policy.mode(),
                    PolicyMode::Yolo | PolicyMode::BypassApprovals
                ))
        {
            return Err(CoreError::Config {
                message:
                    "delegated approval requires OS isolation and standard, auto-edit or plan mode"
                        .into(),
            });
        }
        policy.clear_session_approvals();
        self.approvals.router = router;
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
            .with_state(|state| {
                (
                    state.title().is_some(),
                    state.rewind_points().is_ok_and(|pts| !pts.is_empty()),
                )
            })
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
        match self.apply_setting(setting).await {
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
    ) -> Result<AgentEvent, CoreError> {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return Err(CoreError::Config {
                message: "cannot change settings while compaction is active".to_owned(),
            });
        }
        let defer = matches!(self.active_task, Some(ActiveTask::Turn(_)));
        let event = match setting {
            LiveSetting::PolicyMode(mode) => {
                if self.approvals.router.is_some()
                    && matches!(mode, PolicyMode::Yolo | PolicyMode::BypassApprovals)
                {
                    return Err(CoreError::Config {
                        message: "switch to /approver human before bypassing approvals".into(),
                    });
                }
                if self.config.read_only_locked && mode != PolicyMode::Plan {
                    return Err(CoreError::Config {
                        message: "cannot change mode under --sandbox read-only".to_owned(),
                    });
                }
                if self.config.sandbox_locked_on && mode == PolicyMode::Yolo {
                    return Err(CoreError::Config {
                        message: "cannot enable YOLO mode because OS sandbox is locked on"
                            .to_owned(),
                    });
                }
                let previous = self.policy.read().await.mode();
                if defer {
                    match &mut self.pending_policy_mode {
                        Some((_, cur)) => *cur = mode,
                        None => self.pending_policy_mode = Some((previous, mode)),
                    }
                } else {
                    self.journal
                        .append_payload(EntryPayload::PolicyModeChanged {
                            previous,
                            current: mode,
                        })
                        .await?;
                }
                self.policy.write().await.set_mode(mode);
                self.policy_revision
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                AgentEvent::PolicyModeChanged {
                    previous,
                    current: mode,
                }
            }
            LiveSetting::Thinking(thinking) => {
                if defer {
                    self.pending_thinking = Some(thinking.clone());
                } else {
                    self.journal
                        .append_payload(EntryPayload::ThinkingChanged {
                            thinking: thinking.clone(),
                        })
                        .await?;
                }
                self.config.projection.thinking = thinking.clone();
                *self.thinking.write().await = thinking.clone();
                AgentEvent::ThinkingChanged { thinking }
            }
        };
        self.invalidate_usage_anchor().await;
        Ok(event)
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
