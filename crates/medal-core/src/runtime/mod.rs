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
mod handle;
mod journal;
mod stream;
mod turn;

#[cfg(test)]
mod tests;

use medal_protocol::{AgentEvent, EntryPayload, SessionEntry, SessionId};
use tokio::sync::mpsc;

use crate::error::{CoreError, StateError};
use crate::state::SessionState;

use actor::SessionActor;
use compaction_plan::now_ms;

pub use config::{
    ModelSwitchSpec, RuntimeConfig, RuntimeDeps, RuntimeReconfigSpec, SessionSnapshot,
};
pub use handle::SessionHandle;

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
        let root = SessionEntry::new(
            None,
            now_ms(),
            EntryPayload::SessionCreated {
                model: config.model.clone(),
                system_prompt: config.system_prompt.clone(),
                workspace_root: Some(config.workspace_root.display().to_string()),
            },
        );
        deps.store.append(&session_id, &root).await?;
        state.apply(root)?;

        Self::spawn_actor(state, config, deps).await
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

        // 历史 PolicyModeChanged 只用于审计。投影和压缩必须使用本次 Provider 绑定的模型。
        config
            .projection
            .model_override
            .get_or_insert_with(|| config.model.clone());
        // 若调用方未在启动配置中显式启用思考模式，则延续活跃分支上持久化的 ThinkingChanged。
        if !config.projection.thinking.is_enabled()
            && let Some(saved_thinking) = state.thinking().cloned()
        {
            config.projection.thinking = saved_thinking;
        }

        Self::spawn_actor(state, config, deps).await
    }

    async fn spawn_actor(
        state: SessionState,
        config: RuntimeConfig,
        deps: RuntimeDeps,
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

        let actor = SessionActor::new(state, config, deps, cmd_rx, event_tx);
        tokio::spawn(actor.run());

        Ok((SessionHandle { session_id, cmd_tx }, event_rx))
    }
}
