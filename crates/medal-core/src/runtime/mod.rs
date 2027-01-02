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
mod persistence;
mod revision;
pub use persistence::RuntimeWrite;
pub use revision::{RuntimeCommit, RuntimeGuard, RuntimeRevision, RuntimeState};
mod stream;
mod title;
mod turn;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use medal_protocol::{AgentEvent, EntryPayload, SessionEntry, SessionId, ThinkingConfig};
use tokio::sync::mpsc;

use crate::error::{CoreError, StateError};
use crate::ports::{SessionStore, SessionWriteLock};
use crate::state::SessionState;

use actor::SessionActor;
use compaction_plan::now_ms;
use journal::SessionJournal;

pub use config::{
    BranchState, ModelSwitchSpec, RuntimeConfig, RuntimeDeps, RuntimeReconfigSpec, SessionSnapshot,
    SessionStatus, SessionToolPolicy,
};
pub use handle::{LiveSetting, PendingCompaction, ReconfigureEvents, SessionHandle};

/// 预加载并持有独占写入租约的待恢复会话状态。
///
/// 允许上层在单次磁盘读取与单次事件回放之上完成模型、Provider、思考深度与策略模式解析，
/// 随后直接移交给 [`AgentRuntime::resume_prepared`] 启动后台 Actor，消除重复读取/回放与 TOCTOU 竞争窗口。
#[derive(Debug)]
pub struct PreparedSession {
    state: SessionState,
    write_lock: SessionWriteLock,
}

impl PreparedSession {
    /// 使用已校验的非空 [`SessionState`] 与对应的 [`SessionWriteLock`] 构造 [`PreparedSession`]。
    pub fn new(state: SessionState, write_lock: SessionWriteLock) -> Result<Self, CoreError> {
        if state.is_empty() {
            return Err(CoreError::State(StateError::EmptySession));
        }
        if state.session_id() != write_lock.session_id() {
            return Err(CoreError::Config {
                message: format!(
                    "session write lock mismatch: state is '{}' but lock is '{}'",
                    state.session_id(),
                    write_lock.session_id()
                ),
            });
        }
        Ok(Self { state, write_lock })
    }

    /// 返回绑定的会话 ID。
    pub const fn session_id(&self) -> SessionId {
        self.state.session_id()
    }

    /// 只读访问已回放的会话状态机。
    pub const fn state(&self) -> &SessionState {
        &self.state
    }

    /// 拆解取出内部状态机与独占写入锁。
    pub fn into_parts(self) -> (SessionState, SessionWriteLock) {
        (self.state, self.write_lock)
    }
}

// =============================================================================
// 2. 会话运行时启动入口与 Actor 控制主循环
// =============================================================================

/// 驱动单个 Agent 会话的异步运行时 Actor 入口。
#[derive(Debug, Clone, Copy)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// 初始化一个全新会话并启动后台 Actor。
    ///
    /// 当 `config.defer_session_persistence == true` 时，仅在内存中初始化 `SessionCreated` 根节点，
    /// 直到发送首条用户消息时才获取写锁并落盘；否则立即获取写锁并持久化 `SessionCreated`。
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
        let journal = if config.defer_session_persistence {
            state.apply(root.clone())?;
            SessionJournal::new_deferred(state, Arc::clone(&deps.store), vec![root])
        } else {
            let write_lock = deps.store.acquire_write_lock(&session_id).await?;
            deps.store.append_locked(&write_lock, &root).await?;
            state.apply(root)?;
            SessionJournal::new(state, Arc::clone(&deps.store), write_lock)
        };

        Self::spawn_actor_with_journal(journal, config, deps, initial_thinking).await
    }

    /// 获取目标会话的独占写入租约并单次读取/回放其持久化日志，产出可复用的 [`PreparedSession`]。
    ///
    /// 若该会话已被其他活跃进程或运行时实例占用，立刻返回 [`crate::StoreError::SessionBusy`]。
    pub async fn prepare_resume(
        session_id: SessionId,
        store: &dyn SessionStore,
    ) -> Result<PreparedSession, CoreError> {
        let write_lock = store.acquire_write_lock(&session_id).await?;
        let entries = store.load_entries(&session_id).await?;
        let state = SessionState::from_entries(session_id, entries)?;
        PreparedSession::new(state, write_lock)
    }

    /// 从持久化 [`crate::ports::SessionStore`] 恢复已有会话（重建 DAG，权限取自当前调用方）并启动后台 Actor。
    pub async fn resume(
        session_id: SessionId,
        config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let prepared = Self::prepare_resume(session_id, deps.store.as_ref()).await?;
        Self::resume_prepared(prepared, config, deps).await
    }

    /// 直接在预加载且持有独占写锁的 [`PreparedSession`] 上启动后台 Actor（不再重复读盘或回放）。
    pub async fn resume_prepared(
        prepared: PreparedSession,
        mut config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let (state, write_lock) = prepared.into_parts();
        if state.is_empty() {
            return Err(CoreError::State(StateError::EmptySession));
        }

        // 先捕获调用方基础思考配置作为旧日志回退基线，避免被恢复后的活跃分支 thinking 覆盖；
        // 启动时的配置恢复由 use_saved_thinking 控制，回退时另由 lock_thinking_on_fork 控制。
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

        let journal = SessionJournal::new(state, Arc::clone(&deps.store), write_lock);
        Self::spawn_actor_with_journal(journal, config, deps, initial_thinking).await
    }

    async fn spawn_actor_with_journal(
        journal: SessionJournal,
        config: RuntimeConfig,
        deps: RuntimeDeps,
        initial_thinking: ThinkingConfig,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let session_id = journal.session_id;
        let head_entry_id = journal.with_state(SessionState::head).await;

        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_channel_capacity.max(8));
        let (event_tx, event_rx) = mpsc::channel(config.event_channel_capacity.max(16));

        // 优先投递 SessionReady 确保调用方收到的第一条事件永远是会话就绪信号。
        let _ = event_tx
            .send(AgentEvent::SessionReady {
                session_id,
                head_entry_id,
            })
            .await;

        let actor = SessionActor::new(
            journal,
            head_entry_id,
            config,
            deps,
            initial_thinking,
            cmd_tx.downgrade(),
            cmd_rx,
            event_tx,
        );
        let runtime = actor.runtime.subscribe();
        tokio::spawn(actor.run());

        Ok((
            SessionHandle {
                session_id,
                runtime,
                cmd_tx,
            },
            event_rx,
        ))
    }
}
