//! 单写者日记账（`SessionJournal`）：持有会话级独占写入租约，串行落盘再推进内存 [`SessionState`]。
//!
//! 当开启延迟落盘（`defer_session_persistence`）时，新会话初始处于内存缓冲态（不创建 `.jsonl` 或 `.lock`），
//! 直到首条 [`EntryPayload::UserMessage`] 写入时才一次性获取写锁并按序刷盘。

use std::collections::VecDeque;
use std::sync::Arc;

use medal_protocol::{EntryId, EntryPayload, SessionEntry, SessionId};
use tokio::sync::{Mutex, RwLock};

use crate::error::{CoreError, StateError};
use crate::ports::{SessionStore, SessionWriteLock};
use crate::state::SessionState;

use super::compaction_plan::now_ms;

enum JournalPersistence {
    Deferred {
        pending: VecDeque<SessionEntry>,
    },
    /// 首条缓冲记录开始落盘并已持有写锁，按序逐条弹出直至清空后切入 `Persisted`，
    /// 防止中途 I/O 失败在重试时以相同 `EntryId` 重复写入破坏 JSONL 会话。
    Flushing {
        lease: SessionWriteLock,
        pending: VecDeque<SessionEntry>,
    },
    Persisted {
        lease: SessionWriteLock,
    },
}

#[derive(Clone)]
pub(super) struct SessionJournal {
    pub(super) session_id: SessionId,
    pub(super) state: Arc<RwLock<SessionState>>,
    pub(super) store: Arc<dyn SessionStore>,
    persistence: Arc<Mutex<JournalPersistence>>,
}

impl SessionJournal {
    /// Called only by the idle actor, which must exit immediately on success.
    pub(super) async fn handoff(
        &self,
        head: Option<EntryId>,
        entries: usize,
    ) -> Result<super::PreparedSession, CoreError> {
        let mut persistence = self.persistence.lock().await;
        let mut state = self.state.write().await;
        if state.head() != head || state.len() != entries || state.is_empty() {
            return Err(CoreError::Config {
                message: "session changed during reload; retry".into(),
            });
        }
        if !matches!(
            &*persistence,
            JournalPersistence::Persisted { lease } if lease.session_id() == state.session_id()
        ) {
            return Err(CoreError::Config {
                message: "session is not fully persisted".into(),
            });
        }
        let JournalPersistence::Persisted { lease } = std::mem::replace(
            &mut *persistence,
            JournalPersistence::Deferred {
                pending: VecDeque::new(),
            },
        ) else {
            return Err(CoreError::Config {
                message: "missing session lease".into(),
            });
        };
        let state = std::mem::replace(&mut *state, SessionState::new(self.session_id));
        super::PreparedSession::new(state, lease)
    }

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
                pending: VecDeque::from(initial_entries),
            })),
        }
    }

    pub(super) async fn append_payload(&self, payload: EntryPayload) -> Result<EntryId, CoreError> {
        self.append(payload, |entry| entry.id).await
    }

    /// Compaction events also need the committed checkpoint metadata.
    pub(super) async fn append_checkpoint(
        &self,
        payload: EntryPayload,
    ) -> Result<SessionEntry, CoreError> {
        self.append(payload, Clone::clone).await
    }

    async fn append<T>(
        &self,
        payload: EntryPayload,
        receipt: impl FnOnce(&SessionEntry) -> T,
    ) -> Result<T, CoreError> {
        let mut persistence = self.persistence.lock().await;
        let should_materialize = matches!(payload, EntryPayload::UserMessage { .. });
        let parent_id = self.state.read().await.head();
        let entry = SessionEntry::new(parent_id, now_ms(), payload);

        // 严格“先持久化，再更新内存状态”，若磁盘失败则内存保持干净不变；
        // 延迟刷盘阶段逐条弹出已落盘条目并保留写锁，杜绝部分失败后重复写入相同 EntryId。
        match &mut *persistence {
            JournalPersistence::Persisted { lease } => {
                self.store.append_locked(lease, &entry).await?;
            }
            JournalPersistence::Deferred { pending } => {
                if should_materialize {
                    let lease = self.store.acquire_write_lock(&self.session_id).await?;
                    let drained = std::mem::take(pending);
                    *persistence = JournalPersistence::Flushing {
                        lease,
                        pending: drained,
                    };
                    if let JournalPersistence::Flushing { lease, pending } = &mut *persistence {
                        while let Some(buffered) = pending.front() {
                            self.store.append_locked(lease, buffered).await?;
                            pending.pop_front();
                        }
                        self.store.append_locked(lease, &entry).await?;
                    }
                    let prev = std::mem::replace(
                        &mut *persistence,
                        JournalPersistence::Deferred {
                            pending: VecDeque::new(),
                        },
                    );
                    if let JournalPersistence::Flushing { lease, .. } = prev {
                        *persistence = JournalPersistence::Persisted { lease };
                    }
                } else {
                    pending.push_back(entry.clone());
                }
            }
            JournalPersistence::Flushing { lease, pending } => {
                while let Some(buffered) = pending.front() {
                    self.store.append_locked(lease, buffered).await?;
                    pending.pop_front();
                }
                self.store.append_locked(lease, &entry).await?;
                let prev = std::mem::replace(
                    &mut *persistence,
                    JournalPersistence::Deferred {
                        pending: VecDeque::new(),
                    },
                );
                if let JournalPersistence::Flushing { lease, .. } = prev {
                    *persistence = JournalPersistence::Persisted { lease };
                }
            }
        }
        let result = receipt(&entry);
        self.state.write().await.apply(entry)?;
        Ok(result)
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
                pending.push_back(entry.clone());
            }
            JournalPersistence::Flushing { lease, pending } => {
                while let Some(buffered) = pending.front() {
                    self.store.append_locked(lease, buffered).await?;
                    pending.pop_front();
                }
                self.store.append_locked(lease, &entry).await?;
                let prev = std::mem::replace(
                    &mut *persistence,
                    JournalPersistence::Deferred {
                        pending: VecDeque::new(),
                    },
                );
                if let JournalPersistence::Flushing { lease, .. } = prev {
                    *persistence = JournalPersistence::Persisted { lease };
                }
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
