//! 基于内存 `BTreeMap` 的轻量级 [`SessionStore`] 实现（适用于单测与隔离的子代理）。

use std::any::Any;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use medal_core::{SessionStore, SessionWriteGuard, SessionWriteLock, StoreError};
use medal_protocol::{SessionEntry, SessionId, SessionMeta};
use tokio::sync::RwLock;

use crate::{build_session_meta, sort_sessions_desc};

#[derive(Debug)]
struct MemorySessionWriteGuard {
    session_id: SessionId,
    active_locks: Arc<Mutex<HashSet<SessionId>>>,
}

impl Drop for MemorySessionWriteGuard {
    fn drop(&mut self) {
        self.active_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.session_id);
    }
}

impl SessionWriteGuard for MemorySessionWriteGuard {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 线程安全的内存会话存储后端。
#[derive(Debug, Default)]
pub struct MemorySessionStore {
    sessions: RwLock<BTreeMap<SessionId, Vec<SessionEntry>>>,
    active_locks: Arc<Mutex<HashSet<SessionId>>>,
}

impl MemorySessionStore {
    /// 创建一个空的 [`MemorySessionStore`]。
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(BTreeMap::new()),
            active_locks: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn is_locked(&self, session_id: &SessionId) -> bool {
        self.active_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(session_id)
    }

    fn lock_belongs_to_self(&self, lock: &SessionWriteLock) -> bool {
        lock.downcast_guard::<MemorySessionWriteGuard>()
            .is_some_and(|guard| Arc::ptr_eq(&guard.active_locks, &self.active_locks))
    }
}

#[async_trait]
impl SessionStore for MemorySessionStore {
    async fn acquire_write_lock(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionWriteLock, StoreError> {
        let mut active = self
            .active_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !active.insert(*session_id) {
            return Err(StoreError::SessionBusy {
                session_id: *session_id,
            });
        }
        drop(active);
        Ok(SessionWriteLock::new(
            *session_id,
            Box::new(MemorySessionWriteGuard {
                session_id: *session_id,
                active_locks: Arc::clone(&self.active_locks),
            }),
        ))
    }

    async fn append_locked(
        &self,
        lock: &SessionWriteLock,
        entry: &SessionEntry,
    ) -> Result<(), StoreError> {
        let session_id = lock.session_id();
        if !self.lock_belongs_to_self(lock) {
            return self.append(&session_id, entry).await;
        }
        let mut guard = self.sessions.write().await;
        if entry.parent_id.is_some() && !guard.contains_key(&session_id) {
            return Err(StoreError::SessionNotFound(session_id));
        }
        guard.entry(session_id).or_default().push(entry.clone());
        Ok(())
    }

    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        if self.is_locked(session_id) {
            return Err(StoreError::SessionBusy {
                session_id: *session_id,
            });
        }
        let mut guard = self.sessions.write().await;
        if entry.parent_id.is_some() && !guard.contains_key(session_id) {
            return Err(StoreError::SessionNotFound(*session_id));
        }
        guard.entry(*session_id).or_default().push(entry.clone());
        Ok(())
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        let guard = self.sessions.read().await;
        guard
            .get(session_id)
            .cloned()
            .ok_or(StoreError::SessionNotFound(*session_id))
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let guard = self.sessions.read().await;
        let mut metas: Vec<SessionMeta> = guard
            .iter()
            .filter_map(|(id, entries)| build_session_meta(*id, entries))
            .collect();
        // 按最近活跃时间倒序返回，方便前端展示最近会话
        sort_sessions_desc(&mut metas);
        Ok(metas)
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StoreError> {
        let _lock = self.acquire_write_lock(session_id).await?;
        let mut guard = self.sessions.write().await;
        guard
            .remove(session_id)
            .map(|_| ())
            .ok_or(StoreError::SessionNotFound(*session_id))
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, EntryPayload};

    use super::*;

    #[tokio::test]
    async fn memory_store_appends_loads_and_sorts_sessions() {
        let store = MemorySessionStore::new();
        let s1 = SessionId::new();
        let s2 = SessionId::new();

        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "m1".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let e1_msg = SessionEntry::new(
            Some(e1.id),
            1_100,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("  first session   prompt  ")],
            },
        );
        let e2 = SessionEntry::new(
            None,
            2_000,
            EntryPayload::SessionCreated {
                model: "m2".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );

        store.append(&s1, &e1).await.unwrap();
        store.append(&s1, &e1_msg).await.unwrap();
        store.append(&s2, &e2).await.unwrap();

        assert_eq!(store.load_entries(&s1).await.unwrap().len(), 2);
        assert!(matches!(
            store.load_entries(&SessionId::new()).await,
            Err(StoreError::SessionNotFound(_))
        ));

        let list = store.list_sessions().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, s2);
        assert_eq!(list[1].id, s1);
        assert_eq!(list[1].title.as_deref(), Some("first session prompt"));
    }
}
