//! 隔离的子代理派生原语（[`SubagentSpawner`]）。
//!
//! # 设计要点
//! Subagent **不另起炉灶重写执行引擎**，而是直接复用同一套 [`AgentRuntime`]：
//! - **权限自动收紧**：调用 `PolicyEngine::tighten_for_subagent()`，强制关闭高危 Bypass 并把所有
//!   交互确认降级为 `Deny`，默认禁止子代理继续套娃派生；
//! - **工具白名单裁剪**：通过 `ToolRegistry::scoped` 实现最小权限工具集；
//! - **树形级联取消**：绑定 `parent_cancel.child_token()`，父 Turn 被用户 Ctrl-C 中断时，
//!   子代理会立即级联取消并清理资源。

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{AgentEvent, SessionId, StopReason, TokenUsage};
use tokio_util::sync::CancellationToken;

use crate::context::{ContextBudget, ProjectionConfig, TokenEstimator};
use crate::error::{CoreError, ToolError};
use crate::policy::PolicyEngine;
use crate::ports::{
    CompactionStrategy, ExecutionSandbox, Hook, ModelProvider, ProgressSender, SessionStore,
};
use crate::runtime::{AgentRuntime, RuntimeConfig, RuntimeDeps};
use crate::tool::ToolRegistry;
use crate::truncation::TruncationConfig;

/// 派生子代理时的声明式任务规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentSpec {
    /// 分配给子代理的具体任务指令。
    pub prompt: String,
    /// 子代理的独立系统提示词。
    pub system_prompt: String,
    /// 可选模型覆盖（例如让轻量/快速模型跑只读代码搜索）。
    pub model_override: Option<String>,
    /// 允许子代理使用的工具白名单（为 `None` 时继承父注册表，仍受收紧后策略制约）。
    pub allowed_tools: Option<BTreeSet<String>>,
    /// 子代理允许执行的最大推理迭代步数，防止失控消耗。
    pub max_steps: usize,
}

/// 子代理执行完毕后汇总返回给父代理的精简结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentResult {
    /// 子会话独立 ID（便于事后追溯子代理日志）。
    pub session_id: SessionId,
    /// 子代理提炼的最终答复文本。
    pub final_text: String,
    /// 子代理全过程消耗的总 Token 统计。
    pub usage: TokenUsage,
    /// 子代理终止原因。
    pub stop_reason: StopReason,
}

/// 用于在父工具或编排层内部派生隔离 [`AgentRuntime`] 子会话的工厂。
#[derive(Clone)]
pub struct SubagentSpawner {
    /// 基础模型名。
    pub base_model: String,
    /// 共享工作区根目录。
    pub workspace_root: PathBuf,
    /// LLM 厂商适配器。
    pub provider: Arc<dyn ModelProvider>,
    /// 会话持久化存储（通常与父会话共用或使用独立隔离存储）。
    pub store: Arc<dyn SessionStore>,
    /// 沙箱实现。
    pub sandbox: Arc<dyn ExecutionSandbox>,
    /// 全量父工具注册表（派生时会按 `allowed_tools` 做 `scoped` 裁剪）。
    pub registry: Arc<ToolRegistry>,
    /// 父级策略引擎（派生时自动调用 `tighten_for_subagent` 收紧）。
    pub policy: PolicyEngine,
    /// 生命周期钩子列表。
    pub hooks: Vec<Arc<dyn Hook>>,
    /// 上下文压缩策略。
    pub compactor: Arc<dyn CompactionStrategy>,
    /// Token 估算器。
    pub estimator: Arc<dyn TokenEstimator>,
    /// 上下文预算。
    pub budget: ContextBudget,
    /// 从父代理继承的投影参数（`model_override` / `system_prompt_override` / `system_prompt_suffix` / `cache_key` 会在派生时清理）。
    pub projection: ProjectionConfig,
    /// 单次工具默认超时。
    pub default_tool_timeout: Duration,
    /// 截断配置。
    pub truncation: TruncationConfig,
    /// 是否启用了 OS 沙箱。
    pub sandbox_enabled: bool,
}

impl fmt::Debug for SubagentSpawner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubagentSpawner")
            .field("base_model", &self.base_model)
            .field("workspace_root", &self.workspace_root)
            .field("registry", &self.registry)
            .finish_non_exhaustive()
    }
}

impl SubagentSpawner {
    /// 启动一个隔离的子代理会话并等待其完成，过程中把进度透传给父工具的 `progress` 通道。
    pub async fn run(
        &self,
        spec: SubagentSpec,
        parent_cancel: CancellationToken,
        progress: &ProgressSender,
    ) -> Result<SubagentResult, CoreError> {
        let child_cancel = parent_cancel.child_token();
        let prompt = spec.prompt.clone();
        let (child_config, child_deps) = self.build_child_runtime(spec);

        let (handle, mut event_rx) = AgentRuntime::spawn_new(child_config, child_deps).await?;
        let child_session_id = handle.session_id();
        handle.prompt(prompt).await?;

        let mut all_text = String::new();
        let mut step_text = String::new();
        let mut need_step_separator = false;

        loop {
            tokio::select! {
                () = child_cancel.cancelled() => {
                    let _ = handle.cancel().await;
                    let _ = handle.shutdown().await;
                    // 等待子 Actor 退出（event_tx 释放），确保子工具/子进程完成优雅清理，消除异步竞态
                    let _ = tokio::time::timeout(Duration::from_millis(200), async {
                        while event_rx.recv().await.is_some() {}
                    })
                    .await;
                    return Err(CoreError::Cancelled);
                }
                maybe_evt = event_rx.recv() => {
                    match maybe_evt {
                        Some(AgentEvent::ModelTextDelta { delta, .. }) => {
                            if need_step_separator {
                                if !all_text.is_empty() && !all_text.ends_with('\n') && !delta.starts_with('\n') {
                                    all_text.push('\n');
                                }
                                need_step_separator = false;
                            }
                            step_text.push_str(&delta);
                            all_text.push_str(&delta);
                        }
                        Some(AgentEvent::ToolStarted { tool_name, .. }) => {
                            step_text.clear();
                            if !all_text.is_empty() {
                                need_step_separator = true;
                            }
                            progress.emit(format!("[subagent] running {tool_name}"));
                        }
                        Some(AgentEvent::ToolFinished { tool_name, is_error, .. }) => {
                            let status = if is_error { "failed" } else { "done" };
                            progress.emit(format!("[subagent] {tool_name} {status}"));
                        }
                        Some(AgentEvent::TurnCompleted { usage, stop_reason, .. }) => {
                            let _ = handle.shutdown().await;
                            if stop_reason == StopReason::Cancelled {
                                return Err(CoreError::Cancelled);
                            }
                            let final_text = if step_text.trim().is_empty() {
                                all_text.trim().to_owned()
                            } else {
                                step_text.trim().to_owned()
                            };
                            return Ok(SubagentResult {
                                session_id: child_session_id,
                                final_text,
                                usage,
                                stop_reason,
                            });
                        }
                        Some(AgentEvent::Error { turn_id: Some(_), message, .. } | AgentEvent::Error { recoverable: false, message, .. }) => {
                            let _ = handle.shutdown().await;
                            tracing::warn!(%child_session_id, %message, "subagent failed");
                            return Err(CoreError::Tool(ToolError::ExecutionFailed {
                                message: "subagent failed before completing the task".to_owned(),
                            }));
                        }
                        Some(_) => {}
                        None => {
                            return Err(if child_cancel.is_cancelled() {
                                CoreError::Cancelled
                            } else {
                                CoreError::Tool(ToolError::ExecutionFailed {
                                    message: "subagent event stream closed unexpectedly".to_owned(),
                                })
                            });
                        }
                    }
                }
            }
        }
    }

    fn build_child_runtime(&self, spec: SubagentSpec) -> (RuntimeConfig, RuntimeDeps) {
        let child_registry = match &spec.allowed_tools {
            Some(allowed) => Arc::new(self.registry.scoped(allowed)),
            None => Arc::clone(&self.registry),
        };
        let child_policy = self.policy.tighten_for_subagent();
        let model = spec
            .model_override
            .unwrap_or_else(|| self.base_model.clone());

        let mut child_projection = self.projection.clone();
        child_projection.model_override = None;
        child_projection.system_prompt_override = None;
        child_projection.system_prompt_suffix = None;
        child_projection.cache_key = None;

        let child_config = RuntimeConfig {
            model,
            system_prompt: spec.system_prompt,
            workspace_root: self.workspace_root.clone(),
            budget: self.budget,
            projection: child_projection,
            truncation: self.truncation.clone(),
            default_tool_timeout: self.default_tool_timeout,
            max_turn_steps: spec.max_steps.max(1),
            is_subagent: true,
            sandbox_enabled: self.sandbox_enabled,
            ..RuntimeConfig::default()
        };

        let child_deps = RuntimeDeps {
            provider: Arc::clone(&self.provider),
            store: Arc::clone(&self.store),
            sandbox: Arc::clone(&self.sandbox),
            registry: child_registry,
            policy: child_policy,
            hooks: self.hooks.clone(),
            compactor: Arc::clone(&self.compactor),
            estimator: Arc::clone(&self.estimator),
        };

        (child_config, child_deps)
    }
}
