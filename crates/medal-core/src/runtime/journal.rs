//! 单写者日记账（`SessionJournal`）：持有会话级独占写入租约，串行落盘再推进内存 [`SessionState`]。
//!
//! 当开启延迟落盘（`defer_session_persistence`）时，新会话初始处于内存缓冲态（不创建 `.jsonl` 或 `.lock`），
//! 直到首条 [`EntryPayload::UserMessage`] 写入时才一次性获取写锁并按序刷盘。

use std::sync::Arc;

use medal_protocol::{EntryId, EntryPayload, SessionEntry, SessionId};
use tokio::sync::{Mutex, RwLock};

use crate::error::{CoreError, StateError};
use crate::ports::{SessionStore, SessionWriteLock};
use crate::state::SessionState;

use super::compaction_plan::now_ms;

enum JournalPersistence {
    Deferred { pending: Vec<SessionEntry> },
    Persisted { lease: SessionWriteLock },
}

#[derive(Clone)]
pub(super) struct SessionJournal {
    pub(super) session_id: SessionId,
    pub(super) state: Arc<RwLock<SessionState>>,
    pub(super) store: Arc<dyn SessionStore>,
    persistence: Arc<Mutex<JournalPersistence>>,
}

impl SessionJournal {
    pub(super) fn new(
        state: SessionState,
        store: Arc<dyn SessionStore>,
        session_lease: SessionWriteLock,
    ) -> Self {
        let session_id = state.session_id();
        Self {
            session_id,
            state: Arc::new(RwLock::new(state)),
            store,
            persistence: Arc::new(Mutex::new(JournalPersistence::Persisted {
                lease: session_lease,
            })),
        }
    }

    pub(super) fn new_deferred(
        state: SessionState,
        store: Arc<dyn SessionStore>,
        initial_entries: Vec<SessionEntry>,
    ) -> Self {
        let session_id = state.session_id();
        Self {
            session_id,
            state: Arc::new(RwLock::new(state)),
            store,
            persistence: Arc::new(Mutex::new(JournalPersistence::Deferred {
                pending: initial_entries,
            })),
        }
    }

    pub(super) async fn append_payload(
        &self,
        payload: EntryPayload,
    ) -> Result<SessionEntry, CoreError> {
        let mut persistence = self.persistence.lock().await;
        let should_materialize = matches!(payload, EntryPayload::UserMessage { .. });
        let parent_id = self.state.read().await.head();
        let entry = SessionEntry::new(parent_id, now_ms(), payload);

        // 严格“先持久化，再更新内存状态”，若磁盘失败则内存保持干净不变
        match &mut *persistence {
            JournalPersistence::Persisted { lease } => {
                self.store.append_locked(lease, &entry).await?;
            }
            JournalPersistence::Deferred { pending } => {
                if should_materialize {
                    let lease = self.store.acquire_write_lock(&self.session_id).await?;
                    for buffered in pending.iter() {
                        self.store.append_locked(&lease, buffered).await?;
                    }
                    self.store.append_locked(&lease, &entry).await?;
                    *persistence = JournalPersistence::Persisted { lease };
                } else {
                    pending.push(entry.clone());
                }
            }
        }
        self.state.write().await.apply(entry.clone())?;
        Ok(entry)
    }

    pub(super) async fn fork_to(&self, target_entry_id: EntryId) -> Result<EntryId, CoreError> {
        let mut persistence = self.persistence.lock().await;
        if self.state.read().await.get(target_entry_id).is_none() {
            return Err(CoreError::State(StateError::UnknownEntry(target_entry_id)));
        }
        let entry = SessionEntry::new(
            Some(target_entry_id),
            now_ms(),
            EntryPayload::BranchSwitched { target_entry_id },
        );
        // 先落盘 BranchSwitched 审计节点，保证未发新消息前重启依然精准停留在目标分叉点
        match &mut *persistence {
            JournalPersistence::Persisted { lease } => {
                self.store.append_locked(lease, &entry).await?;
            }
            JournalPersistence::Deferred { pending } => {
                pending.push(entry.clone());
            }
        }
        self.state.write().await.apply(entry)?;
        Ok(target_entry_id)
    }

    pub(super) async fn with_state<R>(&self, f: impl FnOnce(&SessionState) -> R) -> R {
        let guard = self.state.read().await;
        f(&guard)
    }
}
