//! 异步会话运行时内核（`Imperative Shell`）：Actor 控制环、Turn 推理循环、重试与溢出自动恢复。
//!
//! # 并发与死锁免疫设计
//! 1. **顶层 `tokio::select!` 永不阻塞指令面**：Actor 主循环同时轮询控制指令通道 `cmd_rx` 与
//!    当前活跃 Turn 任务 `JoinHandle`。因此当 Turn 内的工具因等待人工确认而挂起时，Actor 仍能
//!    立刻接收 `Command::ApproveTool`、`Command::Cancel`、`Command::Steer` 或 `Command::SetPolicyMode`；
//! 2. **单写者日记账（`SessionJournal`）**：所有对持久化存储与内存 [`SessionState`] 的追加写入
//!    均经过同一个串行写锁，保证“先落盘再推进内存 `HEAD`”，杜绝状态分叉；
//! 3. **树形结构化取消**：`session_token -> turn_token -> batch_token / subagent_token`，任一层级
//!    中断自动级联清理全部在途流与子任务。

mod actor;
mod compaction_plan;
mod config;
mod guardrails;
mod handle;
mod journal;
mod stream;
mod turn;

#[cfg(test)]
mod tests;

use medal_protocol::{AgentEvent, EntryPayload, SessionEntry, SessionId, ThinkingConfig};
use tokio::sync::mpsc;

use crate::error::{CoreError, StateError};
use crate::state::SessionState;

use actor::SessionActor;
use compaction_plan::now_ms;

pub use config::{
    ModelSwitchSpec, RuntimeConfig, RuntimeDeps, RuntimeReconfigSpec, SessionSnapshot,
    SessionStatus, SessionToolPolicy,
};
pub use handle::{LiveSetting, PendingCompaction, SessionHandle};

// =============================================================================
// 2. 会话运行时启动入口与 Actor 控制主循环
// =============================================================================

/// 驱动单个 Agent 会话的异步运行时 Actor 入口。
#[derive(Debug, Clone, Copy)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// 初始化一个全新会话，持久化 `SessionCreated` 根节点并启动后台 Actor。
    pub async fn spawn_new(
        config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let session_id = SessionId::new();
        let mut state = SessionState::new(session_id);
        let initial_thinking = config.projection.thinking.clone();
        let root = SessionEntry::new(
            None,
            now_ms(),
            EntryPayload::SessionCreated {
                model: config.model.clone(),
                provider: config.provider.clone(),
                system_prompt: config.system_prompt.clone(),
                workspace_root: Some(config.workspace_root.display().to_string()),
                thinking: Some(initial_thinking.clone()),
                policy_mode: Some(deps.policy.mode()),
            },
        );
        deps.store.append(&session_id, &root).await?;
        state.apply(root)?;

        Self::spawn_actor(state, config, deps, initial_thinking).await
    }

    /// 从持久化 [`crate::ports::SessionStore`] 恢复已有会话（重建 DAG，权限取自当前调用方）并启动后台 Actor。
    pub async fn resume(
        session_id: SessionId,
        mut config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let entries = deps.store.load_entries(&session_id).await?;
        let state = SessionState::from_entries(session_id, entries)?;
        if state.is_empty() {
            return Err(CoreError::State(StateError::EmptySession));
        }

        // 先捕获调用方基础思考配置作为旧日志回退基线，避免被恢复后的活跃分支 thinking 覆盖；
        // 当 use_saved_thinking 为 false（调用方显式锁定 --effort）时，initial_thinking 保持 caller_thinking，
        // 防止后续 /fork 回退到根节点保存的旧思考配置。
        let caller_thinking = config.projection.thinking.clone();
        let initial_thinking = if config.use_saved_thinking {
            state.initial_thinking().cloned().unwrap_or(caller_thinking)
        } else {
            caller_thinking
        };

        // 历史 PolicyModeChanged 只用于审计（CLI/控制面可按需将恢复的 PolicyMode 传入 deps.policy）。
        // 投影和压缩必须使用本次 Provider 绑定的模型。
        config
            .projection
            .model_override
            .get_or_insert_with(|| config.model.clone());
        if config.provider.is_none() {
            config.provider = state.provider().map(str::to_owned);
        }
        // 当 use_saved_thinking 为 true 且活跃分支持久化了思考配置时，恢复该配置（包含显式关闭思考）。
        if config.use_saved_thinking
            && let Some(saved_thinking) = state.thinking().cloned()
        {
            config.projection.thinking = saved_thinking;
        }

        Self::spawn_actor(state, config, deps, initial_thinking).await
    }

    async fn spawn_actor(
        state: SessionState,
        config: RuntimeConfig,
        deps: RuntimeDeps,
        initial_thinking: ThinkingConfig,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let session_id = state.session_id();
        let head_entry_id = state.head();

        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_channel_capacity.max(8));
        let (event_tx, event_rx) = mpsc::channel(config.event_channel_capacity.max(16));

        // 优先投递 SessionReady 确保调用方收到的第一条事件永远是会话就绪信号。
        let _ = event_tx
            .send(AgentEvent::SessionReady {
                session_id,
                head_entry_id,
            })
            .await;

        let actor = SessionActor::new(state, config, deps, initial_thinking, cmd_rx, event_tx);
        tokio::spawn(actor.run());

        Ok((SessionHandle { session_id, cmd_tx }, event_rx))
    }
}
