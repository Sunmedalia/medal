//! 会话私有的单项缓存。工具规格在注册表内静态，替换注册表时失效。
use super::{SessionActor, effective_projection_for_mode};
use crate::{ContextProjector, CoreError, ProjectionConfig, SessionStatus, ToolRegistry};
use std::sync::{Arc, Weak};

pub(super) struct CachedStatus {
    status: SessionStatus,
    projection: ProjectionConfig,
    registry: Weak<ToolRegistry>,
}

impl SessionActor {
    pub(super) async fn build_status(&mut self) -> Result<SessionStatus, CoreError> {
        let policy_mode = self.policy.read().await.mode();
        let mut projection = effective_projection_for_mode(&self.config.projection, policy_mode);
        projection.thinking = self.thinking.read().await.clone();
        projection.usage_anchor_after = *self.usage_anchor_after.read().await;
        // 估算器在 Actor 生命周期内固定，不跨会话复用。动态估算器默认跳过缓存。
        let cacheable = self.deps.estimator.cacheable();
        let cache = &mut self.cached_status;
        let config = &self.config;
        let deps = &self.deps;
        self.journal
            .with_state(|state| {
                // BranchSwitched 可跳回同一个 HEAD，日志长度仍会变化。
                if cacheable
                    && let Some(old) = cache.as_ref()
                    && old.status.head_entry_id == state.head()
                    && old.status.context.total_dag_entries == state.len()
                    && old.status.model == config.model
                    && old.status.provider == config.provider
                    && old.status.budget == config.budget
                    && old.status.policy_mode == policy_mode
                    && old.projection == projection
                    && old.registry.ptr_eq(&Arc::downgrade(&deps.registry))
                {
                    return Ok(old.status.clone());
                }
                let context = ContextProjector::inspect(
                    state,
                    &deps.registry,
                    &config.budget,
                    deps.estimator.as_ref(),
                    &projection,
                )?;
                let status = SessionStatus {
                    session_id: state.session_id(),
                    title: state.title().map(str::to_owned),
                    workspace_root: state.workspace_root().map(str::to_owned),
                    model: config.model.clone(),
                    provider: config.provider.clone(),
                    head_entry_id: state.head(),
                    policy_mode,
                    thinking: projection.thinking.clone(),
                    budget: config.budget,
                    cumulative_usage: state.cumulative_usage(),
                    context,
                    todos: state.todos().to_vec(),
                };
                if cacheable {
                    *cache = Some(CachedStatus {
                        status: status.clone(),
                        projection,
                        registry: Arc::downgrade(&deps.registry),
                    });
                }
                Ok(status)
            })
            .await
    }
}
