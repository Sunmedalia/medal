//! 纯函数事件溯源会话 DAG 状态机（`Functional Core`）。
//!
//! # 设计要点
//! - **完全同步、零 I/O、零异步锁**：所有状态演进均由纯函数 [`SessionState::apply`] 驱动，
//!   使得重建历史、回放测试、分支遍历达到 100% 确定性；
//! - **只追加、永不原地篡改**：所有历史分支完整留存在 `entries` 中，[`SessionState::fork_to`]
//!   仅移动 `head` 指针即可从任意历史节点开启新分支，而 [`SessionState::active_branch`] 会精准
//!   隔离出当前活跃分支的路径。

use std::collections::{HashMap, HashSet};

use medal_protocol::{EntryId, EntryPayload, SessionEntry, SessionId, TokenUsage};

use crate::error::StateError;

/// 只追加会话事件 DAG 的内存状态视图。
#[derive(Debug, Clone)]
pub struct SessionState {
    session_id: SessionId,
    /// 按 `EntryId` 索引的全部历史节点（包含已分叉的非活跃分支）。
    entries: HashMap<EntryId, SessionEntry>,
    /// 记录节点追加的全局物理顺序（用于有序遍历所有事件或子节点）。
    order: Vec<EntryId>,
    /// 当前活跃分支的尖端指针（`HEAD`）。
    head: Option<EntryId>,
    /// 从 `SessionCreated` 根节点提取的会话默认模型名。
    model: Option<String>,
    /// 从 `SessionCreated` 根节点提取的基础系统提示词。
    system_prompt: Option<String>,
    /// 本会话全部分支累计消耗的 Token 统计。
    cumulative_usage: TokenUsage,
}

impl SessionState {
    /// 创建一个空会话状态，等待写入首个根节点。
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            entries: HashMap::new(),
            order: Vec::new(),
            head: None,
            model: None,
            system_prompt: None,
            cumulative_usage: TokenUsage::default(),
        }
    }

    /// 从持久化存储加载的事件序列确定性地重建完整 [`SessionState`]。
    pub fn from_entries(
        session_id: SessionId,
        entries: impl IntoIterator<Item = SessionEntry>,
    ) -> Result<Self, StateError> {
        let mut state = Self::new(session_id);
        for entry in entries {
            state.apply(entry)?;
        }
        Ok(state)
    }

    /// 返回当前会话 ID。
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 返回当前活跃分支尖端指针 `HEAD`（空会话返回 `None`）。
    pub const fn head(&self) -> Option<EntryId> {
        self.head
    }

    /// 返回会话根节点配置的默认模型名（若已初始化）。
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// 返回会话根节点配置的基础系统提示词（若已初始化）。
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    /// 返回会话累计 Token 消耗。
    pub const fn cumulative_usage(&self) -> TokenUsage {
        self.cumulative_usage
    }

    /// 返回全部分支累计节点总数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 若尚未写入任何事件节点则返回 `true`。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按 [`EntryId`] 精确查找事件节点。
    pub fn get(&self, id: EntryId) -> Option<&SessionEntry> {
        self.entries.get(&id)
    }

    /// 按日志写入顺序返回全部分支上的所有节点。
    pub fn all_entries(&self) -> Vec<&SessionEntry> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .collect()
    }

    /// 纯状态转移函数：校验不变量并应用一条不可变 [`SessionEntry`]。
    ///
    /// 强制守住以下 DAG 不变量：
    /// - 拒绝重复 [`EntryId`]；
    /// - 拒绝指向未知 `parent_id` 的孤儿节点；
    /// - 成功后将 `head` 推进至新节点并同步更新元数据与累计 Token。
    pub fn apply(&mut self, entry: SessionEntry) -> Result<(), StateError> {
        if self.entries.contains_key(&entry.id) {
            return Err(StateError::DuplicateEntry(entry.id));
        }

        if entry.parent_id.is_none() && !self.entries.is_empty() {
            return Err(StateError::MultipleRoots(entry.id));
        }

        // Rust 2024 let-chains：仅在携带 parent_id 且其不存在时报错
        if let Some(parent_id) = entry.parent_id
            && !self.entries.contains_key(&parent_id)
        {
            return Err(StateError::UnknownParent {
                entry_id: entry.id,
                parent_id,
            });
        }

        match &entry.payload {
            EntryPayload::SessionCreated {
                model,
                system_prompt,
            } => {
                self.model = Some(model.clone());
                self.system_prompt = Some(system_prompt.clone());
            }
            EntryPayload::AssistantMessage { usage, .. } => {
                self.cumulative_usage.accumulate(usage);
            }
            _ => {}
        }

        let id = entry.id;
        self.entries.insert(id, entry);
        self.order.push(id);
        self.head = Some(id);
        Ok(())
    }

    /// 非破坏式分叉：将活跃分支指针 `head` 拨回到任意历史节点。
    ///
    /// 后续新写入的节点会自动以 `state.head()` 作为 `parent_id`，从而从 `target_entry_id`
    /// 生长出一条新分支，原有分支的历史数据分毫不损。
    pub fn fork_to(&mut self, target_entry_id: EntryId) -> Result<(), StateError> {
        if !self.entries.contains_key(&target_entry_id) {
            return Err(StateError::UnknownEntry(target_entry_id));
        }
        self.head = Some(target_entry_id);
        Ok(())
    }

    /// 沿 `head -> parent_id -> root` 回溯并反序，返回当前活跃分支从根到 `HEAD` 的正序路径。
    ///
    /// 兄弟/历史分叉分支上的节点会被自然隔离在外；内置 `HashSet` 防环检测避免损坏日志死循环。
    pub fn active_branch(&self) -> Result<Vec<&SessionEntry>, StateError> {
        let Some(mut cursor) = self.head else {
            return Ok(Vec::new());
        };

        let mut visited = HashSet::new();
        let mut reversed = Vec::new();

        loop {
            if !visited.insert(cursor) {
                return Err(StateError::CycleDetected(cursor));
            }
            let entry = self
                .entries
                .get(&cursor)
                .ok_or(StateError::UnknownEntry(cursor))?;
            reversed.push(entry);
            match entry.parent_id {
                Some(parent) => cursor = parent,
                None => break,
            }
        }

        reversed.reverse();
        Ok(reversed)
    }

    /// 查找当前活跃分支上最新的一条 [`EntryPayload::CompactionCheckpoint`]（如有）。
    pub fn latest_compaction(&self) -> Result<Option<&SessionEntry>, StateError> {
        let branch = self.active_branch()?;
        Ok(branch
            .into_iter()
            .rev()
            .find(|entry| matches!(entry.payload, EntryPayload::CompactionCheckpoint { .. })))
    }

    /// 返回直接挂载在 `parent_id` 下的所有子节点（用于展示会话的分叉树结构）。
    pub fn children_of(&self, parent_id: EntryId) -> Vec<&SessionEntry> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .filter(|entry| entry.parent_id == Some(parent_id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, StopReason, TurnId};

    use super::*;

    fn mk_entry(parent: Option<EntryId>, ts: i64, payload: EntryPayload) -> SessionEntry {
        SessionEntry::new(parent, ts, payload)
    }

    #[test]
    fn dag_applies_forks_and_isolates_active_branch() {
        let sid = SessionId::new();
        let mut state = SessionState::new(sid);

        let e1 = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                system_prompt: "sys".to_owned(),
            },
        );
        let e2 = mk_entry(
            Some(e1.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("plan A")],
            },
        );
        let e3 = mk_entry(
            Some(e2.id),
            300,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("reply A")],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );

        state.apply(e1.clone()).unwrap();
        state.apply(e2.clone()).unwrap();
        state.apply(e3.clone()).unwrap();
        assert_eq!(state.model(), Some("claude-sonnet-4"));
        assert_eq!(state.cumulative_usage().total_tokens(), 30);

        // 从 e1 分叉探索方案 B，不影响方案 A 已有节点
        state.fork_to(e1.id).unwrap();
        let e4 = mk_entry(
            state.head(),
            400,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("plan B")],
            },
        );
        state.apply(e4.clone()).unwrap();

        let branch_ids: Vec<EntryId> = state
            .active_branch()
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(branch_ids, vec![e1.id, e4.id]);

        // 验证旧分支依然完好保存在 DAG 中
        assert_eq!(state.len(), 4);
        let children: Vec<EntryId> = state.children_of(e1.id).into_iter().map(|e| e.id).collect();
        assert_eq!(children, vec![e2.id, e4.id]);
    }

    #[test]
    fn rejects_duplicate_and_unknown_parent() {
        let mut state = SessionState::new(SessionId::new());
        let root = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "m".to_owned(),
                system_prompt: "s".to_owned(),
            },
        );
        state.apply(root.clone()).unwrap();

        assert!(matches!(
            state.apply(root),
            Err(StateError::DuplicateEntry(_))
        ));

        let orphan = mk_entry(
            Some(EntryId::new()),
            200,
            EntryPayload::SystemNote {
                note: "orphan".to_owned(),
            },
        );
        assert!(matches!(
            state.apply(orphan),
            Err(StateError::UnknownParent { .. })
        ));

        let second_root = mk_entry(
            None,
            300,
            EntryPayload::SystemNote {
                note: "second root".to_owned(),
            },
        );
        let head_before = state.head();
        let len_before = state.len();
        assert!(matches!(
            state.apply(second_root),
            Err(StateError::MultipleRoots(_))
        ));
        assert_eq!(state.head(), head_before);
        assert_eq!(state.len(), len_before);
    }
}
