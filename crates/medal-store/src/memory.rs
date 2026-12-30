//! 基于内存 `BTreeMap` 的轻量级 [`SessionStore`] 实现（适用于单测与隔离的子代理）。

use std::collections::BTreeMap;

use async_trait::async_trait;
use medal_core::{SessionStore, StoreError};
use medal_protocol::{SessionEntry, SessionId, SessionMeta};
use tokio::sync::RwLock;

use crate::{build_session_meta, sort_sessions_desc};

/// 线程安全的内存会话存储后端。
#[derive(Debug, Default)]
pub struct MemorySessionStore {
    sessions: RwLock<BTreeMap<SessionId, Vec<SessionEntry>>>,
}

impl MemorySessionStore {
    /// 创建一个空的 [`MemorySessionStore`]。
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(BTreeMap::new()),
        }
    }
}

#[async_trait]
impl SessionStore for MemorySessionStore {
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        let mut guard = self.sessions.write().await;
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
