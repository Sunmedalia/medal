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
        let Self {
            provider,
            compactor,
            registry,
            sandbox,
            policy,
            reviewer,
        } = self;
        let record_audit_entries = kind != ChangeKind::RestoreBranch;
        let model_id = cfg
            .projection
            .model_override
            .clone()
            .unwrap_or_else(|| cfg.model.clone());
        let spec = RuntimeReconfigSpec {
            model_id,
            provider_id: cfg.provider.clone(),
            provider,
            compactor,
            budget: cfg.budget,
            max_tokens: cfg.projection.max_tokens,
            thinking: cfg.projection.thinking.clone(),
            cache_ttl: cfg.projection.cache_ttl,
            max_turn_steps: cfg.max_turn_steps,
            max_turn_duration: None,
            max_provider_retries: None,
            max_token_continuations: None,
            max_todo_closure_nudges: None,
            doom_loop_warn_threshold: None,
            doom_loop_break_threshold: None,
            no_progress_warn_threshold: None,
            no_progress_break_threshold: None,
            max_consecutive_error_steps: None,
            synthesize_on_max_steps: None,
            restore_mode_on_fork: None,
            restore_bypass_modes_on_fork: None,
            read_only_locked: None,
            lock_model_on_fork: None,
            lock_thinking_on_fork: None,
            record_audit_entries,
            registry: Some(registry),
            sandbox: Some((sandbox, cfg.sandbox_enabled)),
            policy: Some(policy),
            reviewer,
        }
        .with_runtime_config(cfg);
        if kind == ChangeKind::SelectModel {
            handle.reconfigure_with_events(spec).await
        } else {
            handle.reconfigure(spec).await?;
            Ok(Vec::new())
        }
    }
}
