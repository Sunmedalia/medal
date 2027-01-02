//! A single in-process client owns the event receiver. Commands use independent acknowledgements.
use crate::{
    auth::ProviderAuthUpdate,
    error::AppError,
    reload::{ContextRefreshReport, ReloadReport},
    sandbox::SandboxPolicyUpdate,
    workspace::{Operation, Report},
};
use async_trait::async_trait;
use medal_core::{
    LiveSetting, PolicyRule, RewindPoint, SessionHandle, SessionSnapshot, SessionStatus,
};
use medal_protocol::{
    AgentEvent, ApprovalDecision, ContentBlock, EntryId, PolicyMode, SessionEntry, SessionId,
    ThinkingConfig, ToolCallId, UserQuestionResponse,
};
use tokio::sync::mpsc;

/// Optional host operations for configuration.
#[async_trait]
pub trait ConfigurationHost: Send {
    type Error: From<AppError> + Send;
    async fn reload_config(
        &mut self,
        trust_project: Option<bool>,
    ) -> Result<ReloadReport, Self::Error>;
    async fn refresh_context(&mut self) -> Result<ContextRefreshReport, Self::Error>;
    async fn add_permission_rule(&mut self, rule: PolicyRule) -> Result<String, Self::Error>;
    async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, Self::Error>;
    async fn update_sandbox_policy(
        &mut self,
        update: SandboxPolicyUpdate,
    ) -> Result<String, Self::Error>;
}

/// Optional host operations for credentials.
#[async_trait]
pub trait CredentialHost: Send {
    type Error: From<AppError> + Send;
    async fn save_provider_auth(
        &mut self,
        update: ProviderAuthUpdate,
    ) -> Result<String, Self::Error>;
    async fn remove_provider_auth(&mut self, provider_id: &str) -> Result<bool, Self::Error>;
}

/// Host-specific resource ownership. The default implementation lives in medal-bootstrap.
#[async_trait]
pub trait SessionHost: Sized + Send + Sync {
    type Launch: Send;
    type Error: From<AppError> + Send;
    async fn start(launch: Self::Launch, resume: Option<SessionId>) -> Result<Self, Self::Error>;
    /// Replace the current session, retiring the old actor only after preparation.
    /// Hosts with exclusive writers can transfer the lease directly here.
    async fn reload(&self, launch: Self::Launch) -> Result<Self, Self::Error> {
        let next = Self::start(launch, Some(self.handle().session_id())).await?;
        self.close().await;
        Ok(next)
    }
    fn handle(&self) -> &SessionHandle;
    fn events(&mut self) -> &mut mpsc::Receiver<AgentEvent>;
    async fn inspect(&self, from: usize, op: Operation) -> Result<Report, Self::Error>;
    async fn set_policy_mode(&mut self, mode: PolicyMode) -> Result<AgentEvent, Self::Error>;
    /// Hosts that rebuild runtime dependencies also retain the acknowledged thinking setting.
    async fn set_thinking(&mut self, thinking: ThinkingConfig) -> Result<AgentEvent, AppError> {
        Ok(self
            .handle()
            .apply_setting(LiveSetting::Thinking(thinking))
            .await?)
    }
    async fn select_model(&mut self, model: &str) -> Result<Vec<AgentEvent>, Self::Error>;
    /// Hosts can opt into this capability without implementing unrelated operations.
    fn configuration(&mut self) -> Option<&mut dyn ConfigurationHost<Error = Self::Error>> {
        None
    }
    async fn reload_config(
        &mut self,
        trust_project: Option<bool>,
    ) -> Result<ReloadReport, Self::Error> {
        self.configuration()
            .ok_or_else(|| AppError::Config("config reload is not supported by this host".into()))?
            .reload_config(trust_project)
            .await
    }
    async fn refresh_context(&mut self) -> Result<ContextRefreshReport, Self::Error> {
        self.configuration()
            .ok_or_else(|| {
                AppError::Config("context refresh is not supported by this host".into())
            })?
            .refresh_context()
            .await
    }
    async fn add_permission_rule(&mut self, rule: PolicyRule) -> Result<String, Self::Error> {
        self.configuration()
            .ok_or_else(|| {
                AppError::Config("permission rules are not supported by this host".into())
            })?
            .add_permission_rule(rule)
            .await
    }
    async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, Self::Error> {
        self.configuration()
            .ok_or_else(|| {
                AppError::Config("permission rules are not supported by this host".into())
            })?
            .remove_permission_rule(selector)
            .await
    }
    async fn update_sandbox_policy(
        &mut self,
        update: SandboxPolicyUpdate,
    ) -> Result<String, Self::Error> {
        self.configuration()
            .ok_or_else(|| {
                AppError::Config("sandbox policy updates are not supported by this host".into())
            })?
            .update_sandbox_policy(update)
            .await
    }
    /// Hosts can opt into this capability without implementing unrelated operations.
    fn credentials(&mut self) -> Option<&mut dyn CredentialHost<Error = Self::Error>> {
        None
    }
    async fn save_provider_auth(
        &mut self,
        update: ProviderAuthUpdate,
    ) -> Result<String, Self::Error> {
        self.credentials()
            .ok_or_else(|| {
                AppError::Config("provider auth updates are not supported by this host".into())
            })?
            .save_provider_auth(update)
            .await
    }
    async fn remove_provider_auth(&mut self, provider_id: &str) -> Result<bool, Self::Error> {
        self.credentials()
            .ok_or_else(|| {
                AppError::Config("provider auth updates are not supported by this host".into())
            })?
            .remove_provider_auth(provider_id)
            .await
    }
    async fn after_rewind(&mut self) -> Result<(), Self::Error>;
    async fn close(&self);
}

/// A same-ID reload transfers the existing writer. Every other replacement
/// owns an independent session and must retire the previous owner after readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChange {
    New,
    Resume(SessionId),
    Reload(SessionId),
}

impl SessionChange {
    pub fn plan(current: Option<SessionId>, target: Option<SessionId>) -> Self {
        match target {
            None => Self::New,
            Some(id) if current == Some(id) => Self::Reload(id),
            Some(id) => Self::Resume(id),
        }
    }

    /// Publish the owner and its event generation together, without an await
    /// between them. The returned owner still needs to be shut down.
    #[must_use]
    pub fn publish<T>(self, owner: &mut T, generation: &mut u64, ready: T) -> Option<T> {
        let old = std::mem::replace(owner, ready);
        *generation = generation.saturating_add(1);
        match self {
            Self::Reload(_) => None,
            Self::New | Self::Resume(_) => Some(old),
        }
    }
}

/// Session owner for native clients. Keep draining events while a turn is in flight.
#[derive(Debug)]
pub struct AppSession<H> {
    host: H,
    generation: u64,
}

impl<H: SessionHost> AppSession<H> {
    pub async fn new_session(launch: H::Launch) -> Result<Self, H::Error> {
        Self::open(launch, None).await
    }
    pub async fn resume(launch: H::Launch, id: SessionId) -> Result<Self, H::Error> {
        Self::open(launch, Some(id)).await
    }
    async fn open(launch: H::Launch, id: Option<SessionId>) -> Result<Self, H::Error> {
        Ok(Self {
            host: H::start(launch, id).await?,
            generation: 0,
        })
    }
    /// Reload the same ID or switch to another session. Publish only a ready replacement.
    pub async fn switch_session(
        &mut self,
        launch: H::Launch,
        id: Option<SessionId>,
    ) -> Result<(), H::Error> {
        let change = SessionChange::plan(Some(self.handle().session_id()), id);
        let next = match change {
            SessionChange::Reload(_) => self.host.reload(launch).await?,
            SessionChange::New | SessionChange::Resume(_) => H::start(launch, id).await?,
        };
        if let Some(old) = change.publish(&mut self.host, &mut self.generation, next) {
            old.close().await;
        }
        Ok(())
    }
    pub const fn generation(&self) -> u64 {
        self.generation
    }
    pub const fn host(&self) -> &H {
        &self.host
    }
    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }
    pub fn handle(&self) -> &SessionHandle {
        self.host.handle()
    }
    /// Latest committed runtime, including changes whose caller dropped its reply.
    pub fn runtime_state(&self) -> medal_core::RuntimeState {
        self.handle().runtime_state()
    }
    pub fn events(&mut self) -> &mut mpsc::Receiver<AgentEvent> {
        self.host.events()
    }
    pub async fn prompt(&self, text: impl Into<String>) -> Result<(), AppError> {
        Ok(self.handle().prompt(text).await?)
    }
    pub async fn prompt_blocks(&self, content: Vec<ContentBlock>) -> Result<(), AppError> {
        Ok(self.handle().prompt_blocks(content).await?)
    }
    pub async fn steer(&self, text: impl Into<String>) -> Result<(), AppError> {
        Ok(self.handle().steer(text).await?)
    }
    pub async fn steer_blocks(&self, content: Vec<ContentBlock>) -> Result<(), AppError> {
        Ok(self.handle().steer_blocks(content).await?)
    }
    pub async fn compact(&self, instructions: Option<String>) -> Result<AgentEvent, AppError> {
        Ok(self.handle().compact_confirmed(instructions).await?)
    }
    pub async fn rename(&self, title: impl Into<String>) -> Result<Option<String>, AppError> {
        Ok(self.handle().rename_confirmed(title).await?)
    }
    pub async fn clear_approvals(&self) -> Result<usize, AppError> {
        Ok(self.handle().clear_approvals_confirmed().await?)
    }
    pub async fn active_branch(&self) -> Result<Vec<SessionEntry>, AppError> {
        Ok(self.handle().active_branch().await?)
    }
    pub async fn fork(&self, target: EntryId) -> Result<EntryId, AppError> {
        Ok(self.handle().fork_confirmed(target).await?)
    }
    pub async fn cancel(&self) -> Result<(), AppError> {
        Ok(self.handle().cancel().await?)
    }
    pub async fn approve(
        &self,
        id: ToolCallId,
        decision: ApprovalDecision,
    ) -> Result<(), AppError> {
        Ok(self.handle().approve_tool(id, decision).await?)
    }
    pub async fn answer_question(
        &self,
        id: ToolCallId,
        response: UserQuestionResponse,
    ) -> Result<(), AppError> {
        Ok(self.handle().answer_user_question(id, response).await?)
    }
    /// Effective settings and task list without a full context estimate.
    pub async fn branch_state(&self) -> Result<medal_core::BranchState, AppError> {
        Ok(self.handle().branch_state().await?)
    }
    pub async fn status(&self) -> Result<SessionStatus, AppError> {
        Ok(self.handle().status().await?)
    }
    pub async fn snapshot(&self) -> Result<SessionSnapshot, AppError> {
        Ok(self.handle().snapshot().await?)
    }
    pub async fn set_policy_mode(&mut self, mode: PolicyMode) -> Result<AgentEvent, H::Error> {
        self.host.set_policy_mode(mode).await
    }
    pub async fn set_thinking(&mut self, thinking: ThinkingConfig) -> Result<AgentEvent, AppError> {
        self.host.set_thinking(thinking).await
    }
    pub async fn switch_model(&mut self, model: &str) -> Result<Vec<AgentEvent>, H::Error> {
        self.host.select_model(model).await
    }
    /// Borrow the host's optional configuration capability.
    pub fn configuration(&mut self) -> Option<&mut dyn ConfigurationHost<Error = H::Error>> {
        self.host.configuration()
    }
    /// Borrow the host's optional credentials capability.
    pub fn credentials(&mut self) -> Option<&mut dyn CredentialHost<Error = H::Error>> {
        self.host.credentials()
    }
    pub async fn reload_config(
        &mut self,
        trust_project: Option<bool>,
    ) -> Result<ReloadReport, H::Error> {
        self.host.reload_config(trust_project).await
    }
    pub async fn refresh_context(&mut self) -> Result<ContextRefreshReport, H::Error> {
        self.host.refresh_context().await
    }
    pub async fn add_permission_rule(&mut self, rule: PolicyRule) -> Result<String, H::Error> {
        self.host.add_permission_rule(rule).await
    }
    pub async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, H::Error> {
        self.host.remove_permission_rule(selector).await
    }
    pub async fn update_sandbox_policy(
        &mut self,
        update: SandboxPolicyUpdate,
    ) -> Result<String, H::Error> {
        self.host.update_sandbox_policy(update).await
    }
    pub async fn save_provider_auth(
        &mut self,
        update: ProviderAuthUpdate,
    ) -> Result<String, H::Error> {
        self.host.save_provider_auth(update).await
    }
    pub async fn remove_provider_auth(&mut self, provider_id: &str) -> Result<bool, H::Error> {
        self.host.remove_provider_auth(provider_id).await
    }
    pub async fn changes(&self, from: usize) -> Result<Report, H::Error> {
        self.host.inspect(from, Operation::List).await
    }
    pub async fn preview_restore(&self, from: usize, index: usize) -> Result<Report, H::Error> {
        self.host.inspect(from, Operation::Diff(index)).await
    }
    /// Call only after the client obtains explicit confirmation.
    pub async fn restore(&mut self, from: usize, index: Option<usize>) -> Result<Report, H::Error> {
        self.host.inspect(from, Operation::Restore(index)).await
    }
    /// Rewind chat, optionally restoring tracked files first. A failed restore never moves HEAD.
    pub async fn rewind(
        &mut self,
        point: &RewindPoint,
        restore_files: bool,
    ) -> Result<EntryId, H::Error> {
        let parent = point
            .parent_entry_id
            .ok_or_else(|| AppError::Config("cannot rewind past session root".into()))?;
        if restore_files {
            self.host
                .inspect(
                    point.turn_index,
                    Operation::Rewind {
                        user: point.user_entry_id,
                        parent,
                    },
                )
                .await?;
        } else {
            rewind(self.handle(), point, async { Ok::<_, H::Error>(()) }).await?;
        }
        self.host.after_rewind().await?;
        Ok(parent)
    }
    /// Abandon an interrupted restore after confirmation. Does not undo completed writes.
    pub async fn forget_restore(&mut self) -> Result<(), H::Error> {
        self.host.inspect(1, Operation::Forget).await.map(drop)
    }
    pub async fn shutdown(self) {
        self.host.close().await;
    }
}

/// Check the point before any file I/O. The preparation future is deliberately lazy.
pub async fn rewind<T, E: From<AppError>>(
    handle: &SessionHandle,
    point: &RewindPoint,
    prepare: impl Future<Output = Result<T, E>>,
) -> Result<(EntryId, T), E> {
    let parent = point
        .parent_entry_id
        .ok_or_else(|| AppError::Config("cannot rewind past session root".into()))?;
    if !handle
        .rewind_points()
        .await
        .map_err(AppError::from)?
        .iter()
        .any(|p| {
            p.turn_index == point.turn_index
                && p.user_entry_id == point.user_entry_id
                && p.parent_entry_id == Some(parent)
        })
    {
        return Err(AppError::Config("rewind point changed; refresh and retry".into()).into());
    }
    let report = prepare.await?;
    let head = handle
        .fork_confirmed(parent)
        .await
        .map_err(AppError::from)?;
    Ok((head, report))
}
