//! 纯函数事件溯源会话 DAG 状态机（`Functional Core`）。
//!
//! # 设计要点
//! - **完全同步、零 I/O、零异步锁**：所有状态演进均由纯函数 [`SessionState::apply`] 驱动，
//!   使得重建历史、回放测试、分支遍历达到 100% 确定性；
//! - **只追加、永不原地篡改**：所有历史分支完整留存在 `entries` 中，[`SessionState::fork_to`]
//!   仅移动 `head` 指针即可从任意历史节点开启新分支，而 [`SessionState::active_branch`] 会精准
//!   隔离出当前活跃分支的路径。

use std::collections::HashMap;

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, PolicyMode, SessionEntry, SessionId, ThinkingConfig,
    TodoItem, TokenUsage,
};

use crate::error::StateError;

/// Identity of an append-only session at the point a replacement was prepared.
/// The length distinguishes two visits to the same head after a rewind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRevision {
    pub(crate) session_id: SessionId,
    pub(crate) head: Option<EntryId>,
    pub(crate) entries: usize,
}

/// 活跃分支上的单个可回退用户轮次锚点（供 `/rewind` 展示与无损分叉）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindPoint {
    /// 活跃分支上的用户轮次序号（从 1 开始）。
    pub turn_index: usize,
    /// 该轮 [`EntryPayload::UserMessage`] 自身节点 ID。
    pub user_entry_id: EntryId,
    /// 紧邻该轮之前的父节点 ID（回退撤销该轮即分叉至此节点）。
    pub parent_entry_id: Option<EntryId>,
    /// 单行人类可读预览摘要。
    pub preview: String,
    /// 该轮原始完整用户输入文本（保留换行，供 `/rewind` 后回填到输入框以便编辑重发）。
    pub raw_input: String,
    /// 该轮记录的时间戳（UTC Unix 毫秒）。
    pub timestamp_ms: i64,
}

/// 只追加会话事件 DAG 的内存状态视图。
#[derive(Debug, Clone)]
pub struct SessionState {
    session_id: SessionId,
    /// 只追加，物理顺序即日志顺序。索引在 Vec 扩容后仍然有效。
    entries: Vec<SessionEntry>,
    positions: HashMap<EntryId, usize>,
    /// 从根到 HEAD 的物理下标，普通追加仅压入一个下标。
    active: Vec<usize>,
    /// 活跃分支上的压缩检查点，按物理下标排序。投影可直接 O(1) 定位最新检查点。
    active_compactions: Vec<usize>,
    /// 活跃分支上的任务更新，按物理下标排序。压缩摘要只读取覆盖范围内的最后一次更新。
    active_todo_updates: Vec<usize>,
    active_user_turns: usize,
    /// 当前活跃分支的尖端指针（`HEAD`）。
    head: Option<EntryId>,
    /// 从 `SessionCreated` 根节点或最新 `ModelChanged` 节点提取的当前模型名。
    model: Option<String>,
    /// 从 `SessionCreated` 根节点固化的初始模型名。
    initial_model: Option<String>,
    /// 从 `SessionCreated` 根节点或最新 `ModelChanged` 节点提取的当前 Provider 标识。
    provider: Option<String>,
    /// 从 `SessionCreated` 根节点固化的初始 Provider 标识。
    initial_provider: Option<String>,
    /// 从 `SessionCreated` 根节点提取的基础系统提示词。
    system_prompt: Option<String>,
    /// 创建该会话时绑定的工作区根目录。
    workspace_root: Option<String>,
    /// 通过 `SessionRenamed` 显式设置的会话标题（由当前活跃分支推导）。
    title: Option<String>,
    /// 最近一次生效的思考配置（由当前活跃分支推导）。
    thinking: Option<ThinkingConfig>,
    /// 从 `SessionCreated` 根节点固化的初始思考配置（旧版日志为 `None`）。
    initial_thinking: Option<ThinkingConfig>,
    /// 最近一次生效的策略模式（由当前活跃分支推导）。
    policy_mode: Option<PolicyMode>,
    /// 从 `SessionCreated` 根节点固化的初始策略模式（旧版日志为 `None`）。
    initial_policy_mode: Option<PolicyMode>,
    /// 当前活跃分支上的最新结构化任务清单（由 `TodoListUpdated` 维护，随分叉隔离）。
    todos: Vec<TodoItem>,
    /// 本会话全部分支累计消耗的 Token 统计（包含压缩开销与委派子代理消耗）。
    cumulative_usage: TokenUsage,
}

impl SessionState {
    /// Capture the identity checked by the actor at writer handoff.
    pub fn revision(&self) -> SessionRevision {
        SessionRevision {
            session_id: self.session_id(),
            head: self.head(),
            entries: self.len(),
        }
    }

    /// 创建一个空会话状态，等待写入首个根节点。
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            entries: Vec::new(),
            positions: HashMap::new(),
            active: Vec::new(),
            active_compactions: Vec::new(),
            active_todo_updates: Vec::new(),
            active_user_turns: 0,
            head: None,
            model: None,
            initial_model: None,
            provider: None,
            initial_provider: None,
            system_prompt: None,
            workspace_root: None,
            title: None,
            thinking: None,
            initial_thinking: None,
            policy_mode: None,
            initial_policy_mode: None,
            todos: Vec::new(),
            cumulative_usage: TokenUsage::default(),
        }
    }

    /// 从持久化存储加载的事件序列确定性地重建完整 [`SessionState`]。
    pub fn from_entries(
        session_id: SessionId,
        entries: impl IntoIterator<Item = SessionEntry>,
    ) -> Result<Self, StateError> {
        let mut state = Self::new(session_id);
        let entries = entries.into_iter();
        // JSONL 加载通常提供已知长度。预留连续存储，避免回放中反复搬移大型节点。
        let count = entries.size_hint().0.min(65_536);
        state.entries.reserve_exact(count);
        state.positions.reserve(count);
        state.active.reserve_exact(count);
        // 中间状态不可见。含分叉的日志只在最后沿 HEAD 回溯一次，避免反复重建相同前缀。
        let mut needs_rebuild = false;
        for entry in entries {
            needs_rebuild |= state.append_entry(entry)?;
        }
        if needs_rebuild {
            state.recompute_active_branch_metadata();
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

    /// 返回当前活跃分支生效的模型名（若已初始化）。
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// 返回会话根节点固化的初始模型名（若已初始化）。
    pub fn initial_model(&self) -> Option<&str> {
        self.initial_model.as_deref()
    }

    /// 返回当前活跃分支生效的 Provider 标识（如有）。
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    /// 返回会话根节点固化的初始 Provider 标识（如有）。
    pub fn initial_provider(&self) -> Option<&str> {
        self.initial_provider.as_deref()
    }

    /// 返回会话根节点配置的基础系统提示词（若已初始化）。
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    /// 返回创建会话时绑定的工作区路径（如有）。
    pub fn workspace_root(&self) -> Option<&str> {
        self.workspace_root.as_deref()
    }

    /// 返回最近一次通过 `SessionRenamed` 设置的活跃分支会话标题（如有）。
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// 返回当前活跃分支最新持久化的思考配置（如有）。
    pub const fn thinking(&self) -> Option<&ThinkingConfig> {
        self.thinking.as_ref()
    }

    /// 返回会话根节点固化的初始思考配置（旧版日志为 `None`）。
    pub const fn initial_thinking(&self) -> Option<&ThinkingConfig> {
        self.initial_thinking.as_ref()
    }

    /// 返回当前活跃分支最新持久化的策略模式（如有）。
    pub const fn policy_mode(&self) -> Option<PolicyMode> {
        self.policy_mode
    }

    /// 返回会话根节点固化的初始策略模式（旧版日志为 `None`）。
    pub const fn initial_policy_mode(&self) -> Option<PolicyMode> {
        self.initial_policy_mode
    }

    /// 返回当前活跃分支上的结构化任务清单快照。
    pub fn todos(&self) -> &[TodoItem] {
        &self.todos
    }

    /// 返回会话累计 Token 消耗（含全部分支、上下文压缩与子代理委派消耗）。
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
        self.positions.get(&id).map(|&i| &self.entries[i])
    }

    /// 按日志写入顺序返回全部分支上的所有节点。
    pub fn all_entries(&self) -> Vec<&SessionEntry> {
        self.entries.iter().collect()
    }

    /// 纯状态转移函数：校验不变量并应用一条不可变 [`SessionEntry`]。
    ///
    /// 强制守住以下 DAG 不变量：
    /// - 拒绝重复 [`EntryId`]；
    /// - 拒绝指向未知 `parent_id` 的孤儿节点；
    /// - 成功后将 `head` 推进至新节点并同步更新元数据与累计 Token。
    pub fn apply(&mut self, entry: SessionEntry) -> Result<(), StateError> {
        if self.append_entry(entry)? {
            self.recompute_active_branch_metadata();
        }
        Ok(())
    }

    // 显式切换和旧版日志的父节点跳转均需重建活跃路径。调用者在对外暴露状态前完成重建。
    fn append_entry(&mut self, entry: SessionEntry) -> Result<bool, StateError> {
        if self.positions.contains_key(&entry.id) {
            return Err(StateError::DuplicateEntry(entry.id));
        }

        if entry.parent_id.is_none() && !self.entries.is_empty() {
            return Err(StateError::MultipleRoots(entry.id));
        }

        // Rust 2024 let-chains：仅在携带 parent_id 且其不存在时报错
        if let Some(parent_id) = entry.parent_id
            && !self.positions.contains_key(&parent_id)
        {
            return Err(StateError::UnknownParent {
                entry_id: entry.id,
                parent_id,
            });
        }

        // 若为分支切换审计节点，先校验目标节点存在，确保原子不变量
        let branch_switch_target = match &entry.payload {
            EntryPayload::BranchSwitched { target_entry_id } => {
                if !self.positions.contains_key(target_entry_id) {
                    return Err(StateError::UnknownEntry(*target_entry_id));
                }
                Some(*target_entry_id)
            }
            _ => None,
        };

        self.apply_metadata(&entry.payload);
        let jumped_branch = self.head.is_some() && entry.parent_id != self.head;
        let id = entry.id;
        let index = self.entries.len();
        self.positions.insert(id, index);
        self.entries.push(entry);
        self.head = Some(branch_switch_target.unwrap_or(id));
        let rebuild = branch_switch_target.is_some() || jumped_branch;
        if !rebuild {
            self.push_active(index);
        }
        Ok(rebuild)
    }

    fn push_active(&mut self, index: usize) {
        self.active.push(index);
        match &self.entries[index].payload {
            EntryPayload::CompactionCheckpoint { .. } => self.active_compactions.push(index),
            EntryPayload::TodoListUpdated { .. } => self.active_todo_updates.push(index),
            EntryPayload::UserMessage { .. } => self.active_user_turns += 1,
            _ => {}
        }
    }

    fn apply_metadata(&mut self, payload: &EntryPayload) {
        match payload {
            EntryPayload::SessionCreated {
                model,
                provider,
                system_prompt,
                workspace_root,
                thinking,
                policy_mode,
            } => {
                self.model = Some(model.clone());
                self.initial_model = Some(model.clone());
                self.provider.clone_from(provider);
                self.initial_provider.clone_from(provider);
                self.system_prompt = Some(system_prompt.clone());
                self.workspace_root.clone_from(workspace_root);
                self.initial_thinking.clone_from(thinking);
                if thinking.is_some() {
                    self.thinking.clone_from(thinking);
                }
                self.initial_policy_mode = *policy_mode;
                if policy_mode.is_some() {
                    self.policy_mode = *policy_mode;
                }
            }
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            }
            | EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                ..
            } => {
                if let EntryPayload::ModelAndPolicyChanged { current_mode, .. } = payload {
                    self.policy_mode = Some(*current_mode);
                }
                self.model = Some(current.clone());
                if provider.is_some() {
                    self.provider.clone_from(provider);
                } else if current != previous {
                    self.provider = None;
                }
            }
            EntryPayload::PolicyModeChanged { current, .. } => {
                self.policy_mode = Some(*current);
            }
            EntryPayload::SessionRenamed { title } => {
                self.title = Some(title.clone());
            }
            EntryPayload::ThinkingChanged { thinking } => {
                self.thinking = Some(thinking.clone());
            }
            EntryPayload::TodoListUpdated { items } => {
                self.todos.clone_from(items);
            }
            EntryPayload::AssistantMessage { usage, .. }
            | EntryPayload::CompactionCheckpoint { usage, .. } => {
                self.cumulative_usage.accumulate(usage);
            }
            EntryPayload::ToolResults {
                delegated_usage, ..
            } => {
                self.cumulative_usage.accumulate(delegated_usage);
            }
            _ => {}
        }
    }

    /// 非破坏式分叉：将活跃分支指针 `head` 拨回到任意历史节点，并按新活跃分支重算元数据。
    ///
    /// 后续新写入的节点会自动以 `state.head()` 作为 `parent_id`，从而从 `target_entry_id`
    /// 生长出一条新分支，原有分支的历史数据分毫不损。
    pub fn fork_to(&mut self, target_entry_id: EntryId) -> Result<(), StateError> {
        if !self.positions.contains_key(&target_entry_id) {
            return Err(StateError::UnknownEntry(target_entry_id));
        }
        self.head = Some(target_entry_id);
        self.recompute_active_branch_metadata();
        Ok(())
    }

    /// 计算任意历史节点所在分支的元数据快照（不修改当前 `head`、不克隆整个状态机）。
    ///
    /// 适用于恢复并准备分叉时，在单次事件回放之上解析目标分叉点的模型、Provider、思考深度、策略模式与任务清单。
    pub fn branch_metadata_at(
        &self,
        target_entry_id: EntryId,
    ) -> Result<medal_protocol::ActiveBranchMeta, StateError> {
        if !self.positions.contains_key(&target_entry_id) {
            return Err(StateError::UnknownEntry(target_entry_id));
        }
        let mut indices = Vec::new();
        let mut cursor = Some(target_entry_id);
        while let Some(id) = cursor {
            let index = self.positions[&id];
            indices.push(index);
            cursor = self.entries[index].parent_id;
        }
        indices.reverse();
        Ok(medal_protocol::derive_active_branch_meta(
            indices.into_iter().map(|i| &self.entries[i]),
        ))
    }

    /// 沿当前活跃分支重算 `model` / `provider` / `title` / `thinking` / `policy_mode` / `todos`，委托协议层权威实现消除漂移。
    fn recompute_active_branch_metadata(&mut self) {
        // apply 只接受已存在的父节点并拒绝重复 ID，父下标严格递减，无需逐次构建防环集合。
        self.active.clear();
        self.active_compactions.clear();
        self.active_todo_updates.clear();
        self.active_user_turns = 0;
        let mut cursor = self.head;
        while let Some(id) = cursor {
            let index = self.positions[&id];
            self.push_active(index);
            cursor = self.entries[index].parent_id;
        }
        self.active.reverse();
        self.active_compactions.reverse();
        self.active_todo_updates.reverse();
        let meta = medal_protocol::derive_active_branch_meta(self.active_entries());
        self.model = meta.model;
        self.provider = meta.provider;
        self.title = meta.title;
        self.thinking = meta.thinking;
        self.policy_mode = meta.policy_mode;
        self.todos = meta.todos;
    }

    pub(crate) fn active_entries(
        &self,
    ) -> impl DoubleEndedIterator<Item = &SessionEntry> + ExactSizeIterator {
        self.active.iter().map(|&i| &self.entries[i])
    }

    pub(crate) fn active_len(&self) -> usize {
        self.active.len()
    }

    /// 返回从根至 HEAD 的活跃路径，保留原接口以兼容已有调用方。
    pub fn active_branch(&self) -> Result<Vec<&SessionEntry>, StateError> {
        Ok(self.active_entries().collect())
    }

    /// 若 `id` 位于当前活跃分支上则返回 `true`。
    pub fn is_active_entry(&self, id: EntryId) -> bool {
        self.active_position(id).is_some()
    }

    /// 父节点必须先于子节点落盘，故只需在当前分支上二分，不能直接使用全局日志下标。
    pub(crate) fn active_position(&self, id: EntryId) -> Option<usize> {
        self.active.binary_search(self.positions.get(&id)?).ok()
    }

    pub(crate) fn active_suffix(&self, start: usize) -> Vec<&SessionEntry> {
        self.active[start..]
            .iter()
            .map(|&i| &self.entries[i])
            .collect()
    }

    pub(crate) fn todos_before(&self, start: usize) -> Option<&[TodoItem]> {
        let limit = self
            .active
            .get(start)
            .copied()
            .unwrap_or(self.entries.len());
        let count = self.active_todo_updates.partition_point(|&i| i < limit);
        let last = self.active_todo_updates.get(count.checked_sub(1)?)?;
        match &self.entries[*last].payload {
            EntryPayload::TodoListUpdated { items } => Some(items),
            _ => None,
        }
    }

    /// 查找当前活跃分支上最新的一条 [`EntryPayload::CompactionCheckpoint`]（如有）。
    pub fn latest_compaction(&self) -> Result<Option<&SessionEntry>, StateError> {
        Ok(self
            .active_compactions
            .last()
            .map(|&index| &self.entries[index]))
    }

    /// 返回直接挂载在 `parent_id` 下的所有子节点（用于展示会话的分叉树结构）。
    pub fn children_of(&self, parent_id: EntryId) -> Vec<&SessionEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.parent_id == Some(parent_id))
            .collect()
    }

    /// User turns on the active branch, including turns covered by compaction.
    pub const fn user_turn_count(&self) -> usize {
        self.active_user_turns
    }

    /// 列出当前活跃分支上的全部用户消息轮次，供 `/rewind` 按轮次无损回退。
    pub fn rewind_points(&self) -> Result<Vec<RewindPoint>, StateError> {
        let mut points = Vec::with_capacity(self.active_user_turns);
        let mut turn_index = 0usize;

        for entry in self.active_entries() {
            if let EntryPayload::UserMessage { content } = &entry.payload {
                turn_index += 1;
                points.push(RewindPoint {
                    turn_index,
                    user_entry_id: entry.id,
                    parent_entry_id: entry.parent_id,
                    preview: summarize_user_blocks(content, 80),
                    raw_input: extract_user_raw_input(content),
                    timestamp_ms: entry.timestamp_ms,
                });
            }
        }

        Ok(points)
    }
}

fn summarize_user_blocks(blocks: &[ContentBlock], max_chars: usize) -> String {
    medal_protocol::first_text_preview(blocks, max_chars)
        .unwrap_or_else(|| "(non-text message)".to_owned())
}

fn extract_user_raw_input(blocks: &[ContentBlock]) -> String {
    if let [ContentBlock::Text { text }] = blocks {
        return strip_attached_workspace_context(text).to_owned();
    }
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            parts.push(strip_attached_workspace_context(text));
        }
    }
    parts.join("\n")
}

/// 剥离 `@path` 展开后追加的末尾 `<attached_workspace_context>...</attached_workspace_context>` 区块，
/// 避免 `/rewind` 将数十 KiB 展开附件内容灌入输入框并在重新提交时重复展开。
fn strip_attached_workspace_context(text: &str) -> &str {
    const OPEN: &str = "\n\n<attached_workspace_context>\n";
    const CLOSE: &str = "</attached_workspace_context>";
    let trimmed_end = text.trim_end();
    if trimmed_end.ends_with(CLOSE)
        && let Some(idx) = trimmed_end.rfind(OPEN)
    {
        return &trimmed_end[..idx];
    }
    text
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, StopReason, TurnId};

    use super::*;

    fn mk_entry(parent: Option<EntryId>, ts: i64, payload: EntryPayload) -> SessionEntry {
        SessionEntry::new(parent, ts, payload)
    }

    #[test]
    fn batch_replay_matches_online_state_across_repeated_switches() {
        let sid = SessionId::new();
        let mut online = SessionState::new(sid);
        let mut entries: Vec<SessionEntry> = Vec::new();
        for i in 0..128 {
            let previous = online.head();
            let payload = match i % 4 {
                0 => EntryPayload::SessionRenamed {
                    title: format!("branch {i}"),
                },
                1 => EntryPayload::AssistantMessage {
                    turn_id: TurnId::new(),
                    content: vec![],
                    usage: TokenUsage {
                        input_tokens: 1,
                        ..TokenUsage::default()
                    },
                    stop_reason: StopReason::EndTurn,
                },
                2 => EntryPayload::BranchSwitched {
                    target_entry_id: entries[i / 2].id,
                },
                _ => EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("test")],
                },
            };
            let entry = mk_entry(previous, 100, payload);
            online.apply(entry.clone()).unwrap();
            entries.push(entry);
            let restored = SessionState::from_entries(sid, entries.clone()).unwrap();
            let expected = online.rewind_points().unwrap().len();
            assert_eq!(online.user_turn_count(), expected);
            assert_eq!(restored.user_turn_count(), expected);
            assert_eq!(restored.head(), online.head());
            assert_eq!(restored.title(), online.title());
            assert_eq!(
                restored.active_branch().unwrap(),
                online.active_branch().unwrap()
            );
            assert_eq!(restored.cumulative_usage(), online.cumulative_usage());
        }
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
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/repo".to_owned()),
                thinking: None,
                policy_mode: None,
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
                provider: None,
                system_prompt: "s".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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

    #[test]
    fn tracks_title_workspace_model_changes_and_rewind_points() {
        let mut state = SessionState::new(SessionId::new());
        let root = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/ws".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(
                    medal_protocol::ReasoningEffort::Medium,
                )),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let u1 = mk_entry(
            Some(root.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("first prompt")],
            },
        );
        let renamed = mk_entry(
            Some(u1.id),
            250,
            EntryPayload::SessionRenamed {
                title: "fix cli".to_owned(),
            },
        );
        let model_changed = mk_entry(
            Some(renamed.id),
            260,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let u2 = mk_entry(
            Some(model_changed.id),
            300,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("second prompt")],
            },
        );

        for entry in [&root, &u1, &renamed, &model_changed, &u2] {
            state.apply(entry.clone()).unwrap();
        }

        assert_eq!(state.workspace_root(), Some("/tmp/ws"));
        assert_eq!(state.title(), Some("fix cli"));
        assert_eq!(state.model(), Some("gpt-6.3-astra"));

        let points = state.rewind_points().unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].turn_index, 1);
        assert_eq!(points[0].user_entry_id, u1.id);
        assert_eq!(points[0].parent_entry_id, Some(root.id));
        assert_eq!(points[0].preview, "first prompt");
        assert_eq!(points[1].turn_index, 2);
        assert_eq!(points[1].parent_entry_id, Some(model_changed.id));
    }

    #[test]
    fn branch_switched_persists_head_and_isolates_active_branch_metadata() {
        let mut state = SessionState::new(SessionId::new());
        let root = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let rename_a = mk_entry(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "abandoned branch title".to_owned(),
            },
        );
        let model_a = mk_entry(
            Some(rename_a.id),
            210,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let thinking_a = mk_entry(
            Some(model_a.id),
            220,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::High),
            },
        );
        let policy_a = mk_entry(
            Some(thinking_a.id),
            230,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::BypassApprovals,
            },
        );
        let switched = mk_entry(
            Some(root.id),
            300,
            EntryPayload::BranchSwitched {
                target_entry_id: root.id,
            },
        );

        for e in [
            &root,
            &rename_a,
            &model_a,
            &thinking_a,
            &policy_a,
            &switched,
        ] {
            state.apply(e.clone()).unwrap();
        }

        // BranchSwitched 后 head 精准指向 root，且不再受废弃分支的 model/provider/title/thinking/policy 污染
        assert_eq!(state.head(), Some(root.id));
        assert_eq!(state.model(), Some("claude-sonnet-5-6"));
        assert_eq!(state.provider(), Some("anthropic"));
        assert_eq!(state.policy_mode(), Some(PolicyMode::Standard));
        assert_eq!(state.initial_policy_mode(), Some(PolicyMode::Standard));
        assert_eq!(state.title(), None);
        assert_eq!(state.thinking(), None);
        let active_ids: Vec<EntryId> = state
            .active_branch()
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(active_ids, vec![root.id]);
    }

    #[test]
    fn legacy_fork_without_branch_switched_recomputes_active_branch_metadata() {
        let root = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let rename_a = mk_entry(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "abandoned branch A".to_owned(),
            },
        );
        let model_a = mk_entry(
            Some(rename_a.id),
            210,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let thinking_a = mk_entry(
            Some(model_a.id),
            220,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::Max),
            },
        );
        // 旧版分叉日志：无 BranchSwitched 节点，分支 B 直接把 parent_id 指回 root
        let user_b = mk_entry(
            Some(root.id),
            300,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("branch B")],
            },
        );

        let rebuilt = SessionState::from_entries(
            SessionId::new(),
            vec![root, rename_a, model_a, thinking_a, user_b],
        )
        .unwrap();
        assert_eq!(rebuilt.model(), Some("claude-sonnet-5-6"));
        assert_eq!(rebuilt.provider(), Some("anthropic"));
        assert_eq!(rebuilt.title(), None);
        assert_eq!(rebuilt.thinking(), None);
    }

    #[test]
    fn fork_to_reverts_initial_provider_thinking_and_policy_mode() {
        let mut state = SessionState::new(SessionId::new());
        let init_thinking = ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::Medium);
        let root = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo".to_owned()),
                thinking: Some(init_thinking.clone()),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let changed_model = mk_entry(
            Some(root.id),
            200,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let changed_policy = mk_entry(
            Some(changed_model.id),
            210,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::AutoEdit,
            },
        );
        let changed_thinking = mk_entry(
            Some(changed_policy.id),
            220,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::disabled(),
            },
        );

        for e in [&root, &changed_model, &changed_policy, &changed_thinking] {
            state.apply(e.clone()).unwrap();
        }
        assert_eq!(state.model(), Some("gpt-6.3-astra"));
        assert_eq!(state.provider(), Some("openai"));
        assert_eq!(state.policy_mode(), Some(PolicyMode::AutoEdit));
        assert_eq!(state.thinking(), Some(&ThinkingConfig::disabled()));
        assert_eq!(state.initial_thinking(), Some(&init_thinking));
        assert_eq!(state.initial_policy_mode(), Some(PolicyMode::Standard));

        state.fork_to(root.id).unwrap();
        assert_eq!(state.model(), Some("claude-sonnet-5-6"));
        assert_eq!(state.provider(), Some("anthropic"));
        assert_eq!(state.policy_mode(), Some(PolicyMode::Standard));
        assert_eq!(state.thinking(), Some(&init_thinking));
    }

    #[test]
    fn model_changed_without_provider_clears_stale_provider_when_model_differs() {
        let mut state = SessionState::new(SessionId::new());
        let root = mk_entry(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let same_model = mk_entry(
            Some(root.id),
            200,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "claude-sonnet-5-6".to_owned(),
                provider: None,
            },
        );
        let diff_model = mk_entry(
            Some(same_model.id),
            300,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: None,
            },
        );

        state.apply(root).unwrap();
        assert_eq!(state.provider(), Some("anthropic"));
        state.apply(same_model).unwrap();
        assert_eq!(state.provider(), Some("anthropic"));
        state.apply(diff_model).unwrap();
        assert_eq!(state.model(), Some("gpt-6.3-astra"));
        assert_eq!(state.provider(), None);
    }
}
