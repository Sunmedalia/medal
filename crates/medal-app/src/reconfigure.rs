//! 热切换、配置重载和回退共用同一组运行时依赖与提交规则。
use medal_core::{
    CompactionStrategy, CoreError, ExecutionSandbox, ModelProvider, PolicyEngine, RuntimeConfig,
    RuntimeReconfigSpec, SessionHandle, ToolRegistry,
};
use medal_protocol::AgentEvent;
use std::sync::Arc;

/// 决定通知投递方式及是否追加审计记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// 调用方直接呈现本次变更通知。
    SelectModel,
    /// 由会话事件流通知订阅者。
    Reload,
    /// 对齐回退后的分支，不追加新的审计节点。
    RestoreBranch,
}

/// 同一次配置解析产生的适配器。提交时整体移交给运行时。
pub struct RuntimeServices {
    pub provider: Arc<dyn ModelProvider>,
    pub compactor: Arc<dyn CompactionStrategy>,
    pub registry: Arc<ToolRegistry>,
    pub sandbox: Arc<dyn ExecutionSandbox>,
    pub policy: PolicyEngine,
    pub reviewer: Option<Option<medal_core::approval::ApprovalRouter>>,
}

impl std::fmt::Debug for RuntimeServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeServices")
            .field("mode", &self.policy.mode())
            .finish_non_exhaustive()
    }
}

impl RuntimeServices {
    /// 成功后调用方才能发布新配置。仅显式选模返回需直接渲染的通知。
    pub async fn apply(
        self,
        handle: &SessionHandle,
        cfg: &RuntimeConfig,
        kind: ChangeKind,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        self.apply_with_prompt(handle, cfg, kind, None).await
    }

    /// An explicit prompt replaces the live prompt only if Core accepts the entire change.
    pub async fn apply_with_prompt(
        self,
        handle: &SessionHandle,
        cfg: &RuntimeConfig,
        kind: ChangeKind,
        system_prompt: Option<String>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        self.apply_with_write(handle, cfg, kind, system_prompt, None)
            .await
    }

    /// Commit host persistence after Core admission and before publishing adapters.
    pub async fn apply_with_write(
        self,
        handle: &SessionHandle,
        cfg: &RuntimeConfig,
        kind: ChangeKind,
        system_prompt: Option<String>,
        write: Option<medal_core::RuntimeWrite>,
    ) -> Result<Vec<AgentEvent>, CoreError> {
        Ok(self
            .apply_checked(handle, cfg, kind, system_prompt, write, None)
            .await?
            .value)
    }

    /// Commit against the revision used to prepare the adapters.
    pub async fn apply_checked(
        self,
        handle: &SessionHandle,
        cfg: &RuntimeConfig,
        kind: ChangeKind,
        system_prompt: Option<String>,
        write: Option<medal_core::RuntimeWrite>,
        guard: Option<medal_core::RuntimeGuard>,
    ) -> Result<medal_core::RuntimeCommit<Vec<AgentEvent>>, CoreError> {
        let Self {
            provider,
            compactor,
            registry,
            sandbox,
            policy,
            reviewer,
        } = self;
        let record_audit_entries = kind != ChangeKind::RestoreBranch;
        let mut spec = RuntimeReconfigSpec::from_config(cfg, provider, compactor)
            .with_record_audit_entries(record_audit_entries);
        spec.registry = Some(registry);
        spec.sandbox = Some((sandbox, cfg.sandbox_enabled));
        spec.policy = Some(policy);
        spec.reviewer = reviewer;
        let delivery = match kind {
            ChangeKind::SelectModel => medal_core::ReconfigureEvents::Inline,
            ChangeKind::Reload | ChangeKind::RestoreBranch => medal_core::ReconfigureEvents::Stream,
        };
        handle
            .apply_runtime_update_checked(spec, delivery, system_prompt, write, guard)
            .await
    }
}
