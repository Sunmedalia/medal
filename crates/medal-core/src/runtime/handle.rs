//! 异步会话外部控制句柄（[`SessionHandle`]）与 Actor 内部消息协议。

use std::fmt;

use medal_protocol::{
    AgentEvent, Command, ContentBlock, EntryId, PolicyMode, SessionEntry, SessionId,
    ThinkingConfig, ToolCallId, UserQuestionResponse,
};
use tokio::sync::{mpsc, oneshot};

use crate::{CoreError, RuntimeCommit, RuntimeGuard, RuntimeRevision, RuntimeState};

use super::config::{
    BranchState, ModelSwitchSpec, RuntimeReconfigSpec, SessionSnapshot, SessionStatus,
    SessionToolPolicy,
};

/// 供外层（CLI / TUI / SDK）驱动会话运行时的并发安全控制句柄。
#[derive(Clone)]
pub struct SessionHandle {
    pub(super) session_id: SessionId,
    pub(super) runtime: tokio::sync::watch::Receiver<RuntimeState>,
    pub(super) cmd_tx: mpsc::Sender<ActorMessage>,
}

/// 已入队的手动压缩确认句柄，保证调用方在监听取消信号前请求已送达 Actor。
#[derive(Debug)]
pub struct PendingCompaction(oneshot::Receiver<Result<AgentEvent, CoreError>>);

impl PendingCompaction {
    /// 等待已提交的手动压缩完成并返回结果。
    pub async fn wait(self) -> Result<AgentEvent, CoreError> {
        self.0.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before acknowledging request".to_owned(),
        })?
    }
}

/// 可在回合中即时生效的设置。回合中的审计记录延迟到工具结果之后追加。
#[derive(Debug, Clone)]
pub enum LiveSetting {
    PolicyMode(PolicyMode),
    Thinking(ThinkingConfig),
}

/// Choose one notification path for a runtime update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconfigureEvents {
    /// Reserve event capacity before committing. Return no duplicate notifications.
    Stream,
    /// Return this update's events directly without consuming the session queue.
    Inline,
}

pub(super) type Reply<T> = oneshot::Sender<Result<T, CoreError>>;

pub(super) enum ActorMessage {
    ToolHistory {
        reply: Reply<(crate::snapshots::ToolHistory, PolicyMode)>,
        reservation: Option<oneshot::Receiver<WorkspaceCommit>>,
    },
    Handoff {
        revision: crate::SessionRevision,
        reply: Reply<super::PreparedSession>,
    },
    SetReviewer {
        router: Option<crate::approval::ApprovalRouter>,
        write: Option<crate::RuntimeWrite>,
        expected: Option<RuntimeRevision>,
        reply: Reply<RuntimeCommit<()>>,
    },
    Fork {
        target: EntryId,
        reply: Reply<EntryId>,
    },
    Rename {
        title: String,
        reply: Reply<Option<String>>,
    },
    AutoRename {
        title: String,
    },
    ClearApprovals {
        reply: Reply<usize>,
    },
    Compact {
        instructions: Option<String>,
        reply: Reply<AgentEvent>,
    },
    ApplySetting {
        setting: LiveSetting,
        write: Option<crate::RuntimeWrite>,
        expected: Option<RuntimeRevision>,
        reply: Reply<RuntimeCommit<AgentEvent>>,
    },
    Command(Command),
    Cancel(std::time::Instant),
    SwitchModel {
        spec: Box<ModelSwitchSpec>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    Reconfigure {
        spec: Box<RuntimeReconfigSpec>,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
        write: Option<crate::RuntimeWrite>,
        guard: Option<RuntimeGuard>,
        reply: Reply<RuntimeCommit<Vec<AgentEvent>>>,
    },
    UpdateSystemPrompt {
        system_prompt: String,
        expected: Option<RuntimeRevision>,
        reply: Reply<RuntimeCommit<()>>,
    },
    RewindPoints {
        reply: Reply<Vec<crate::RewindPoint>>,
    },
    BranchState {
        reply: Reply<BranchState>,
    },
    RuntimeState {
        reply: Reply<RuntimeState>,
    },
    ToolPolicy {
        reply: Reply<SessionToolPolicy>,
    },
    Status {
        reply: Reply<SessionStatus>,
    },
    Snapshot {
        reply: oneshot::Sender<Result<SessionSnapshot, CoreError>>,
    },
    ActiveBranch {
        require_idle: bool,
        reply: oneshot::Sender<Result<Vec<SessionEntry>, CoreError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

pub(super) struct WorkspaceCommit {
    pub target: EntryId,
    pub reply: Reply<EntryId>,
    pub after_fork: Box<dyn FnOnce() + Send>,
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    /// Last published runtime state. The actor rechecks a submitted revision at admission.
    pub fn runtime_state(&self) -> RuntimeState {
        self.runtime.borrow().clone()
    }

    /// Read only turn boundaries and successful call identities.
    pub async fn tool_history(&self) -> Result<crate::snapshots::ToolHistory, CoreError> {
        self.request(|reply| ActorMessage::ToolHistory {
            reply,
            reservation: None,
        })
        .await
        .map(|(history, _)| history)
    }

    /// Serialize an idle workspace write and optional branch switch with commands, including
    /// shutdown and lease handoff. Callbacks run on the blocking pool and must not call the actor.
    /// The reservation travels with blocking work even if the awaiting client is dropped.
    pub async fn update_workspace<T, E>(
        &self,
        target: Option<EntryId>,
        work: impl FnOnce(crate::snapshots::ToolHistory, PolicyMode) -> Result<T, E> + Send + 'static,
        after_fork: impl FnOnce() + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<CoreError> + Send + 'static,
    {
        let (finish, reservation) = oneshot::channel();
        let (history, mode) = self
            .request(|reply| ActorMessage::ToolHistory {
                reply,
                reservation: Some(reservation),
            })
            .await?;
        let (output, finish) = tokio::task::spawn_blocking(move || (work(history, mode), finish))
            .await
            .map_err(|e| CoreError::Config {
                message: e.to_string(),
            })?;
        let output = output?;
        if let Some(target) = target {
            let (reply, ack) = oneshot::channel();
            let closed = || CoreError::Config {
                message: "session closed during workspace rewind".into(),
            };
            finish
                .send(WorkspaceCommit {
                    target,
                    reply,
                    after_fork: Box::new(after_fork),
                })
                .map_err(|_| closed())?;
            ack.await.map_err(|_| closed())??;
        }
        Ok(output)
    }

    /// Replace the reviewer between turns. Existing session grants are cleared.
    pub async fn set_reviewer(
        &self,
        router: Option<crate::approval::ApprovalRouter>,
    ) -> Result<(), CoreError> {
        self.set_reviewer_with_write(router, None).await
    }

    /// Coordinate an optional durable change with this update. See [`crate::RuntimeWrite`].
    pub async fn set_reviewer_with_write(
        &self,
        router: Option<crate::approval::ApprovalRouter>,
        write: Option<crate::RuntimeWrite>,
    ) -> Result<(), CoreError> {
        self.set_reviewer_checked(router, write, None).await?;
        Ok(())
    }

    /// Optionally require a matching actor revision before any side effects.
    pub async fn set_reviewer_checked(
        &self,
        router: Option<crate::approval::ApprovalRouter>,
        write: Option<crate::RuntimeWrite>,
        expected: Option<RuntimeRevision>,
    ) -> Result<RuntimeCommit<()>, CoreError> {
        self.request(|reply| ActorMessage::SetReviewer {
            router,
            write,
            expected,
            reply,
        })
        .await
    }
    /// Stop an idle persisted actor and transfer its exclusive lease without unlocking.
    /// A stale projection or a busy actor leaves the current session running.
    pub async fn handoff(
        &self,
        head: Option<EntryId>,
        entries: usize,
    ) -> Result<super::PreparedSession, CoreError> {
        self.handoff_if_current(crate::SessionRevision {
            session_id: self.session_id,
            head,
            entries,
        })
        .await
    }

    /// Transfer the writer only if this idle actor still owns the exact session
    /// revision used to prepare the replacement. Success retires the actor.
    pub async fn handoff_if_current(
        &self,
        revision: crate::SessionRevision,
    ) -> Result<super::PreparedSession, CoreError> {
        self.request(|reply| ActorMessage::Handoff { revision, reply })
            .await
    }
    async fn request<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> ActorMessage,
    ) -> Result<T, CoreError> {
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(build(reply))
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        response.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before acknowledging request".to_owned(),
        })?
    }

    /// 返回本次设置的确认事件，不向公共事件流重复投递。
    pub async fn apply_setting(&self, setting: LiveSetting) -> Result<AgentEvent, CoreError> {
        self.apply_setting_with_write(setting, None).await
    }

    /// Coordinate an optional durable change with this update. See [`crate::RuntimeWrite`].
    pub async fn apply_setting_with_write(
        &self,
        setting: LiveSetting,
        write: Option<crate::RuntimeWrite>,
    ) -> Result<AgentEvent, CoreError> {
        Ok(self
            .apply_setting_checked(setting, write, None)
            .await?
            .value)
    }

    /// Optionally require a matching actor revision before any side effects.
    pub async fn apply_setting_checked(
        &self,
        setting: LiveSetting,
        write: Option<crate::RuntimeWrite>,
        expected: Option<RuntimeRevision>,
    ) -> Result<RuntimeCommit<AgentEvent>, CoreError> {
        self.request(|reply| ActorMessage::ApplySetting {
            setting,
            write,
            expected,
            reply,
        })
        .await
    }

    /// 等待分叉持久化并返回新的分支头。
    pub async fn fork_confirmed(&self, target: EntryId) -> Result<EntryId, CoreError> {
        self.request(|reply| ActorMessage::Fork { target, reply })
            .await
    }

    /// 返回已持久化的标题。回合中返回 None 表示已排队，落盘后由公共事件通知。
    pub async fn rename_confirmed(
        &self,
        title: impl Into<String>,
    ) -> Result<Option<String>, CoreError> {
        let title = title.into();
        self.request(|reply| ActorMessage::Rename { title, reply })
            .await
    }

    /// 返回本次清除的审批数。
    pub async fn clear_approvals_confirmed(&self) -> Result<usize, CoreError> {
        self.request(|reply| ActorMessage::ClearApprovals { reply })
            .await
    }

    /// 将手动压缩请求先入队到 Actor，再返回用于等待结果的句柄（避免取消信号在入队前反超）。
    pub async fn start_compact_confirmed(
        &self,
        instructions: Option<String>,
    ) -> Result<PendingCompaction, CoreError> {
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::Compact {
                instructions,
                reply,
            })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        Ok(PendingCompaction(response))
    }

    /// 等待手动压缩完成。可通过另一个句柄调用 cancel 取消。
    pub async fn compact_confirmed(
        &self,
        instructions: Option<String>,
    ) -> Result<AgentEvent, CoreError> {
        self.start_compact_confirmed(instructions)
            .await?
            .wait()
            .await
    }

    /// 返回绑定的会话 ID。
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 发送任意协议 [`Command`] 到会话运行时。
    pub async fn send(&self, cmd: Command) -> Result<(), CoreError> {
        let message = match cmd {
            Command::Cancel => ActorMessage::Cancel(std::time::Instant::now()),
            other => ActorMessage::Command(other),
        };
        self.cmd_tx
            .send(message)
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })
    }

    /// 发起一轮纯文本对话 Turn。
    pub async fn prompt(&self, text: impl Into<String>) -> Result<(), CoreError> {
        self.prompt_blocks(vec![ContentBlock::text(text)]).await
    }

    /// 使用多内容块发起一轮对话 Turn。
    pub async fn prompt_blocks(&self, content: Vec<ContentBlock>) -> Result<(), CoreError> {
        self.send(Command::Prompt { content }).await
    }

    /// 在 Turn 运行中途注入纠偏引导内容。
    pub async fn steer(&self, text: impl Into<String>) -> Result<(), CoreError> {
        self.steer_blocks(vec![ContentBlock::text(text)]).await
    }

    /// 使用多内容块在 Turn 运行中途注入纠偏引导内容。
    pub async fn steer_blocks(&self, content: Vec<ContentBlock>) -> Result<(), CoreError> {
        self.send(Command::Steer { content }).await
    }

    /// 取消当前正在运行的 Turn。
    pub async fn cancel(&self) -> Result<(), CoreError> {
        self.send(Command::Cancel).await
    }

    /// 回复挂起的人工审批请求。
    pub async fn approve_tool(
        &self,
        call_id: ToolCallId,
        decision: medal_protocol::ApprovalDecision,
    ) -> Result<(), CoreError> {
        self.send(Command::ApproveTool { call_id, decision }).await
    }

    /// 回复挂起的 `ask_user` 用户提问请求。
    pub async fn answer_user_question(
        &self,
        call_id: ToolCallId,
        response: UserQuestionResponse,
    ) -> Result<(), CoreError> {
        self.send(Command::AnswerUserQuestion { call_id, response })
            .await
    }

    /// 运行中动态切换 [`PolicyMode`]（支持切入/退出 Bypass 或 `Plan` 模式并在会话日志审计留痕）。
    pub async fn set_policy_mode(&self, mode: PolicyMode) -> Result<(), CoreError> {
        self.send(Command::SetPolicyMode { mode }).await
    }

    /// 动态更新推理/思考配置（如 `/effort`）。
    pub async fn set_thinking(&self, thinking: ThinkingConfig) -> Result<(), CoreError> {
        self.send(Command::SetThinking { thinking }).await
    }

    /// 更新当前会话标题并写入事件日志（如 `/rename`）。
    pub async fn rename_session(&self, title: impl Into<String>) -> Result<(), CoreError> {
        self.send(Command::RenameSession {
            title: title.into(),
        })
        .await
    }

    /// 清空当前会话已授予的工具级临时放行许可。
    pub async fn clear_session_approvals(&self) -> Result<(), CoreError> {
        self.send(Command::ClearSessionApprovals).await
    }

    /// 在空闲时热切换当前会话的底层模型与 Provider，并写入 `ModelChanged` 审计节点。
    /// 若事件接收端仍打开但通道已满，在提交前返回错误以避免死锁。
    pub async fn switch_model(&self, spec: ModelSwitchSpec) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::SwitchModel {
                spec: Box::new(spec),
                reply: tx,
            })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before acknowledging model switch".to_owned(),
        })?
    }

    /// 在空闲时热重载运行时 Provider、沙箱、策略与预算配置。事件通道满时在提交前返回错误。
    pub async fn reconfigure(&self, spec: RuntimeReconfigSpec) -> Result<(), CoreError> {
        self.apply_runtime_update(spec, ReconfigureEvents::Stream, None)
            .await
            .map(drop)
    }

    /// 将本次变更通知与确认一同返回，不写入事件队列，也不消费其他命令的事件。
    pub async fn reconfigure_with_events(
        &self,
        spec: RuntimeReconfigSpec,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        self.apply_runtime_update(spec, ReconfigureEvents::Inline, None)
            .await
    }

    /// Commit adapters and an optional fully composed prompt in one idle-actor command.
    /// Passing `None` preserves the current prompt and any resume suffix.
    pub async fn apply_runtime_update(
        &self,
        spec: RuntimeReconfigSpec,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        self.apply_runtime_update_with_write(spec, delivery, system_prompt, None)
            .await
    }

    /// Coordinate an optional durable change with this update. See [`crate::RuntimeWrite`].
    pub async fn apply_runtime_update_with_write(
        &self,
        spec: RuntimeReconfigSpec,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
        write: Option<crate::RuntimeWrite>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        Ok(self
            .apply_runtime_update_checked(spec, delivery, system_prompt, write, None)
            .await?
            .value)
    }

    /// Optionally require a matching actor revision before any side effects.
    pub async fn apply_runtime_update_checked(
        &self,
        spec: RuntimeReconfigSpec,
        delivery: ReconfigureEvents,
        system_prompt: Option<String>,
        write: Option<crate::RuntimeWrite>,
        guard: Option<RuntimeGuard>,
    ) -> Result<RuntimeCommit<Vec<AgentEvent>>, CoreError> {
        self.request(|reply| ActorMessage::Reconfigure {
            spec: Box::new(spec),
            delivery,
            system_prompt,
            write,
            guard,
            reply,
        })
        .await
    }

    /// 在空闲时热更新当前会话的系统提示词（用于 `/memory reload` 或 `/settings load_project_memory` 立即生效）。
    pub async fn update_system_prompt(&self, system_prompt: String) -> Result<(), CoreError> {
        self.update_system_prompt_checked(system_prompt, None)
            .await?;
        Ok(())
    }

    /// Optionally require a matching actor revision before any side effects.
    pub async fn update_system_prompt_checked(
        &self,
        system_prompt: String,
        expected: Option<RuntimeRevision>,
    ) -> Result<RuntimeCommit<()>, CoreError> {
        self.request(|reply| ActorMessage::UpdateSystemPrompt {
            system_prompt,
            expected,
            reply,
        })
        .await
    }

    /// Read the current branch settings and todos without estimating context or building rewind points.
    pub async fn branch_state(&self) -> Result<BranchState, CoreError> {
        self.request(|reply| ActorMessage::BranchState { reply })
            .await
    }

    /// Read the effective mode without cloning tools or session grants.
    pub async fn policy_mode(&self) -> Result<PolicyMode, CoreError> {
        Ok(self.ordered_runtime_state().await?.policy_mode)
    }

    /// Read committed settings in FIFO order after all previously enqueued commands.
    pub async fn ordered_runtime_state(&self) -> Result<RuntimeState, CoreError> {
        self.request(|reply| ActorMessage::RuntimeState { reply })
            .await
    }

    /// 按需生成活跃分支的回退点，不投影模型请求。
    pub async fn rewind_points(&self) -> Result<Vec<crate::RewindPoint>, CoreError> {
        self.request(|reply| ActorMessage::RewindPoints { reply })
            .await
    }
    /// 按需读取工具目录和会话审批。
    pub async fn tool_policy(&self) -> Result<SessionToolPolicy, CoreError> {
        self.request(|reply| ActorMessage::ToolPolicy { reply })
            .await
    }

    /// 读取状态栏摘要。连续读取相同投影时复用已计算的上下文统计。
    pub async fn status(&self) -> Result<SessionStatus, CoreError> {
        self.request(|reply| ActorMessage::Status { reply }).await
    }

    /// 获取当前运行时的只读全量状态快照（上下文拆解、工具表、策略模式与回退点）。
    pub async fn snapshot(&self) -> Result<SessionSnapshot, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::Snapshot { reply: tx })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before returning snapshot".to_owned(),
        })?
    }

    /// 返回当前活跃分支从根节点到 `HEAD` 的正序持久化条目列表（用于 TUI 会话重放）。
    pub async fn active_branch(&self) -> Result<Vec<SessionEntry>, CoreError> {
        self.request(|reply| ActorMessage::ActiveBranch {
            require_idle: false,
            reply,
        })
        .await
    }
    /// Check idleness and read the active branch in one actor message. The owning client
    /// must serialize subsequent turns with workspace changes.
    pub async fn idle_branch(&self) -> Result<Vec<SessionEntry>, CoreError> {
        self.request(|reply| ActorMessage::ActiveBranch {
            require_idle: true,
            reply,
        })
        .await
    }

    /// 在空闲时主动触发上下文压缩。
    pub async fn compact(&self, instructions: Option<String>) -> Result<(), CoreError> {
        self.send(Command::Compact { instructions }).await
    }

    /// 在空闲时将活跃分支 `HEAD` 无损切换至历史节点。
    pub async fn fork(&self, from_entry_id: EntryId) -> Result<(), CoreError> {
        self.send(Command::Fork { from_entry_id }).await
    }

    /// 优雅关闭会话运行时，等待后台任务退出并释放会话级独占写入锁后返回。
    pub async fn shutdown(&self) -> Result<(), CoreError> {
        let (reply, done) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::Shutdown { reply })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        let _ = done.await;
        Ok(())
    }
}
