use super::{
    ActiveCompaction, ActiveTask, ActiveTurn, AgentEvent, CompactionMode, CompletedTask,
    ContentBlock, CoreError, EntryPayload, ErrorCode, Reply, SessionActor, SessionEntry,
    StopReason, TokenUsage, TurnId, TurnRunner, map_error_code,
};
impl SessionActor {
    pub(super) async fn wait_active_task(active_task: Option<&mut ActiveTask>) -> CompletedTask {
        match active_task {
            Some(ActiveTask::Turn(turn)) => {
                let result = (&mut turn.handle).await;
                // Cancel 也可能落在 run_loop 返回与 after_turn 完成之间。
                let result = result.map(|(usage, reason)| {
                    if turn.token.is_cancelled() && reason != StopReason::Failed {
                        (usage, StopReason::Cancelled)
                    } else {
                        (usage, reason)
                    }
                });
                CompletedTask::Turn(turn.turn_id, result)
            }
            Some(ActiveTask::Compaction(comp)) => {
                CompletedTask::Compaction((&mut comp.handle).await, comp.reply.take())
            }
            None => std::future::pending().await,
        }
    }

    pub(super) async fn finish_turn(
        &mut self,
        turn_id: TurnId,
        result: Result<(TokenUsage, StopReason), tokio::task::JoinError>,
    ) {
        let (usage, stop_reason) = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                self.emit_error(
                    Some(turn_id),
                    ErrorCode::Internal,
                    format!("turn task panicked or aborted: {err}"),
                    true,
                )
                .await;
                (TokenUsage::default(), StopReason::Failed)
            }
        };
        self.flush_deferred_config_entries(false).await;
        let _ = self
            .event_tx
            .send(AgentEvent::TurnCompleted {
                turn_id,
                usage,
                stop_reason,
            })
            .await;

        if matches!(stop_reason, StopReason::Cancelled | StopReason::Failed) {
            self.steer_queue.lock().await.clear();
            return;
        }

        // 若 Turn 临近结束窗口内刚好到达新的 Steer 指令，立即接续启动下一轮，避免静默丢失
        let pending_steers: Vec<ContentBlock> = {
            let mut queue = self.steer_queue.lock().await;
            queue.drain(..).flatten().collect()
        };
        if !pending_steers.is_empty() {
            self.start_turn(pending_steers).await;
        }
    }

    pub(super) async fn finish_compaction(
        &self,
        result: Result<Result<Option<SessionEntry>, CoreError>, tokio::task::JoinError>,
        reply: Option<Reply<AgentEvent>>,
    ) {
        let outcome = match result {
            Ok(Ok(Some(SessionEntry {
                id,
                payload:
                    EntryPayload::CompactionCheckpoint {
                        covers_up_to,
                        estimated_tokens,
                        ..
                    },
                ..
            }))) => Ok(AgentEvent::ContextCompacted {
                checkpoint_id: id,
                covers_up_to,
                estimated_tokens,
            }),
            Ok(Ok(_)) => Err(CoreError::Config {
                message: "nothing to compact in active branch".into(),
            }),
            Ok(Err(err)) => Err(err),
            Err(err) => {
                let message = format!("compaction task panicked or aborted: {err}");
                if let Some(reply) = reply {
                    let _ = reply.send(Err(CoreError::Config { message }));
                } else {
                    self.emit_error(None, ErrorCode::Internal, message, true)
                        .await;
                }
                return;
            }
        };
        if let Some(reply) = reply {
            let _ = reply.send(outcome);
            return;
        }
        match outcome {
            Ok(event) => {
                let _ = self.event_tx.send(event).await;
            }
            Err(CoreError::Cancelled) => {
                self.emit_error(
                    None,
                    ErrorCode::Cancelled,
                    "compaction cancelled".into(),
                    true,
                )
                .await;
            }
            Err(CoreError::Config { message }) => self.emit_busy_error(&message).await,
            Err(err) => {
                self.emit_error(None, map_error_code(&err), err.to_string(), true)
                    .await;
            }
        }
    }

    pub(super) async fn cancel_active_task(&self, requested: std::time::Instant) {
        tracing::debug!(
            active = self.active_task.is_some(),
            dispatch_us = requested.elapsed().as_micros(),
            event_backlog = self.event_tx.max_capacity() - self.event_tx.capacity(),
            "runtime cancel dispatched"
        );
        match &self.active_task {
            Some(ActiveTask::Turn(turn)) => {
                turn.token.cancel();
                self.steer_queue.lock().await.clear();
                self.approvals.cancel_all().await;
                self.questions.cancel_all().await;
            }
            Some(ActiveTask::Compaction(comp)) => comp.token.cancel(),
            None => {}
        }
    }

    pub(super) fn start_manual_compact(
        &mut self,
        instructions: Option<String>,
        reply: Option<Reply<AgentEvent>>,
    ) {
        let token = self.session_token.child_token();
        let runner = TurnRunner::from_actor(self, token.clone());
        let handle = tokio::spawn(async move {
            runner
                .compact_active_branch(instructions, CompactionMode::Full, true, false)
                .await
        });
        self.active_task = Some(ActiveTask::Compaction(ActiveCompaction {
            reply,
            token,
            handle,
        }));
    }

    pub(super) async fn start_turn(&mut self, initial_prompt: Vec<ContentBlock>) {
        self.steer_queue.lock().await.clear();
        self.maybe_spawn_auto_title(&initial_prompt).await;

        let turn_token = self.session_token.child_token();
        let runner = TurnRunner::from_actor(self, turn_token.clone());
        let turn_id = TurnId::new();

        let handle = tokio::spawn(runner.execute(turn_id, initial_prompt));

        self.active_task = Some(ActiveTask::Turn(ActiveTurn {
            turn_id,
            token: turn_token,
            handle,
        }));
    }

    pub(super) async fn shutdown_active_task(&mut self) {
        self.session_token.cancel();
        self.approvals.cancel_all().await;
        self.questions.cancel_all().await;
        if let Some(task) = self.active_task.take() {
            match task {
                ActiveTask::Turn(turn) => {
                    turn.token.cancel();
                    let (usage, stop_reason) = match turn.handle.await {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            self.emit_error_mode(
                                Some(turn.turn_id),
                                ErrorCode::Internal,
                                format!("turn task panicked or aborted: {err}"),
                                true,
                                true,
                            )
                            .await;
                            (TokenUsage::default(), StopReason::Failed)
                        }
                    };
                    self.flush_deferred_config_entries(true).await;
                    // 停机路径禁止阻塞在未排空的事件通道上，避免调用方持有 event_rx 等待 shutdown 时死锁。
                    let _ = self.event_tx.try_send(AgentEvent::TurnCompleted {
                        turn_id: turn.turn_id,
                        usage,
                        stop_reason,
                    });
                }
                ActiveTask::Compaction(mut comp) => {
                    comp.token.cancel();
                    let res = comp.handle.await;
                    if let Some(reply) = comp.reply.take() {
                        self.finish_compaction(res, Some(reply)).await;
                    }
                }
            }
        }
    }
}
