use super::{
    ActiveTask, AgentEvent, Arc, ContentBlock, CoreError, EntryPayload, SessionActor,
    extract_title_seed, spawn_auto_title_task,
};
impl SessionActor {
    pub(super) async fn handle_rename_session(
        &mut self,
        title: String,
    ) -> Result<Option<String>, CoreError> {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return Err(CoreError::Config {
                message: "cannot rename session while compaction is active".into(),
            });
        }
        let title = title.trim().to_owned();
        if title.is_empty() {
            return Err(CoreError::Config {
                message: "session title must not be empty".into(),
            });
        }
        // 用户显式手动重命名始终优先于任何在途或待落盘的 AI 自动标题
        self.pending_auto_rename = None;
        if let Some(tok) = self.auto_title_cancel.take() {
            tok.cancel();
        }
        self.auto_title_triggered = true;
        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            // 不在 ToolUse 与 ToolResults 之间插入标题节点。
            self.pending_rename = Some(title);
            return Ok(None);
        }
        self.journal
            .append_payload(EntryPayload::SessionRenamed {
                title: title.clone(),
            })
            .await?;
        Ok(Some(title))
    }

    pub(super) async fn handle_auto_rename(&mut self, title: String) {
        let title = title.trim().to_owned();
        if title.is_empty() || self.pending_rename.is_some() {
            return;
        }
        let (already_titled, has_user_msg) = self
            .journal
            .with_state(|state| {
                (
                    state.title().is_some(),
                    state.rewind_points().is_ok_and(|pts| !pts.is_empty()),
                )
            })
            .await;
        if already_titled {
            return;
        }
        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            self.pending_auto_rename = Some(title);
            return;
        }
        if !has_user_msg || matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return;
        }
        if self
            .journal
            .append_payload(EntryPayload::SessionRenamed {
                title: title.clone(),
            })
            .await
            .is_ok()
        {
            let _ = self
                .event_tx
                .send(AgentEvent::SessionRenamed { title })
                .await;
        }
    }

    pub(super) async fn maybe_spawn_auto_title(&mut self, initial_prompt: &[ContentBlock]) {
        if !self.config.auto_title || self.auto_title_triggered || self.pending_rename.is_some() {
            return;
        }
        let should_generate = self
            .journal
            .with_state(|state| {
                state.title().is_none() && state.rewind_points().is_ok_and(|pts| pts.is_empty())
            })
            .await;
        if !should_generate {
            self.auto_title_triggered = true;
            return;
        }
        let Some(seed) = extract_title_seed(initial_prompt) else {
            return;
        };
        self.auto_title_triggered = true;
        let title_cancel = self.session_token.child_token();
        self.auto_title_cancel = Some(title_cancel.clone());
        spawn_auto_title_task(
            Arc::clone(&self.deps.provider),
            self.config.model.clone(),
            seed,
            self.self_cmd_tx.clone(),
            title_cancel,
        );
    }
}
