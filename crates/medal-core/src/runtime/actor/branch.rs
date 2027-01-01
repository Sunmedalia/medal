use super::{
    ContextProjector, CoreError, EntryId, PolicyMode, SessionActor, SessionSnapshot, SessionState,
    effective_projection_for_mode,
};
impl SessionActor {
    pub(super) async fn branch_state(&self) -> crate::BranchState {
        let policy_mode = self.policy.read().await.mode();
        let thinking = self.thinking.read().await.clone();
        self.journal
            .with_state(|state| crate::BranchState {
                session_id: state.session_id(),
                head_entry_id: state.head(),
                model: self.config.model.clone(),
                provider: self.config.provider.clone(),
                policy_mode,
                thinking,
                todos: state.todos().to_vec(),
            })
            .await
    }

    pub(super) async fn tool_policy(&self) -> crate::SessionToolPolicy {
        let tools = self.deps.registry.specs();
        let policy = self.policy.read().await;
        crate::SessionToolPolicy {
            session_id: self.journal.session_id,
            tools,
            policy_mode: policy.mode(),
            session_approved_tools: policy.session_approved_tools().clone(),
            session_approved_patterns: policy.session_approved_patterns().clone(),
        }
    }

    pub(super) async fn build_snapshot(&self) -> Result<SessionSnapshot, CoreError> {
        let crate::SessionToolPolicy {
            policy_mode,
            session_approved_tools,
            session_approved_patterns,
            tools,
            ..
        } = self.tool_policy().await;
        let live_thinking = self.thinking.read().await.clone();
        let mut base_proj = self.config.projection.clone();
        base_proj.thinking = live_thinking.clone();
        base_proj.usage_anchor_after = *self.usage_anchor_after.read().await;
        let effective_projection = effective_projection_for_mode(&base_proj, policy_mode);
        let snapshot = self
            .journal
            .with_state(|state| -> Result<SessionSnapshot, CoreError> {
                let context = ContextProjector::inspect(
                    state,
                    &self.deps.registry,
                    &self.config.budget,
                    self.deps.estimator.as_ref(),
                    &effective_projection,
                )?;
                let rewind_points = state.rewind_points()?;
                Ok(SessionSnapshot {
                    session_id: state.session_id(),
                    title: state.title().map(str::to_owned),
                    workspace_root: state.workspace_root().map(str::to_owned),
                    model: self.config.model.clone(),
                    provider: self.config.provider.clone(),
                    head_entry_id: state.head(),
                    policy_mode,
                    thinking: live_thinking,
                    budget: self.config.budget,
                    cumulative_usage: state.cumulative_usage(),
                    session_approved_tools,
                    session_approved_patterns,
                    tools,
                    context,
                    rewind_points,
                    todos: state.todos().to_vec(),
                })
            })
            .await?;
        Ok(snapshot)
    }

    pub(super) async fn handle_fork(
        &mut self,
        from_entry_id: EntryId,
    ) -> Result<EntryId, CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot fork session while a task is active".into(),
            });
        }
        let (before_model, before_provider, before_policy_mode) = self
            .journal
            .with_state(|s| {
                (
                    s.model().map(str::to_owned),
                    s.provider().map(str::to_owned),
                    s.policy_mode(),
                )
            })
            .await;

        let new_head_id = self.journal.fork_to(from_entry_id).await?;
        // 同步活跃分支的持久化思考/模型/Provider/策略元数据到内存态，但不额外发射变更事件以保持 Fork 单事件契约
        let (after_model, after_provider, after_thinking, after_policy_mode) = self
            .journal
            .with_state(|s| {
                (
                    s.model().map(str::to_owned),
                    s.provider().map(str::to_owned),
                    s.thinking().cloned(),
                    s.policy_mode(),
                )
            })
            .await;

        // A host may resolve saved thinking itself at startup. Only the live fork lock
        // determines whether later rewinds can restore branch settings.
        if !self.config.lock_thinking_on_fork {
            let next_thinking = after_thinking.unwrap_or_else(|| self.initial_thinking.clone());
            *self.thinking.write().await = next_thinking.clone();
            self.config.projection.thinking = next_thinking;
        }

        if !self.config.lock_model_on_fork {
            let model_changed = after_model != before_model;
            if model_changed && let Some(reverted_model) = after_model {
                self.config.model.clone_from(&reverted_model);
                self.config.projection.model_override = Some(reverted_model);
            }
            // 旧日志可能始终缺少 provider。切换模型时必须清空上一模型的运行时值，
            // 交由应用按新模型重新解析。显式锁定时保留模型与 provider 整体。
            if model_changed || after_provider != before_provider {
                self.config.provider = after_provider;
            }
        }
        if !self.config.read_only_locked
            && self.config.restore_mode_on_fork
            && after_policy_mode != before_policy_mode
        {
            let next_mode = after_policy_mode.unwrap_or(self.initial_policy_mode);
            let allow_mode = match next_mode {
                PolicyMode::BypassApprovals | PolicyMode::Yolo
                    if self.approvals.router.is_some() =>
                {
                    false
                }
                PolicyMode::BypassApprovals => {
                    self.config.restore_bypass_modes_on_fork && self.config.sandbox_enabled
                }
                PolicyMode::Yolo => {
                    self.config.restore_bypass_modes_on_fork && !self.config.sandbox_locked_on
                }
                _ => true,
            };
            if allow_mode {
                self.policy.write().await.set_mode(next_mode);
                self.policy_revision
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
            }
        }

        let next_anchor_after = if self.config.projection.system_prompt_override.is_some()
            || self.config.projection.system_prompt_suffix.is_some()
        {
            self.journal.with_state(SessionState::head).await
        } else {
            None
        };
        *self.usage_anchor_after.write().await = next_anchor_after;
        // 分叉/回退后取消在途自动标题，避免已放弃轮次的旧标题延迟覆写到新分支；
        // 若回退后当前分支尚无任何用户消息，则允许下一轮首条消息重新生成 AI 标题。
        self.pending_auto_rename = None;
        if let Some(tok) = self.auto_title_cancel.take() {
            tok.cancel();
        }
        let has_user_msg_after_fork = self
            .journal
            .with_state(|s| {
                s.active_entries()
                    .any(|e| matches!(e.payload, medal_protocol::EntryPayload::UserMessage { .. }))
            })
            .await;
        if !has_user_msg_after_fork {
            self.auto_title_triggered = false;
        }
        Ok(new_head_id)
    }
}
