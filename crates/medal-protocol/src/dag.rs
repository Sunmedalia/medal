//! 会话事件 DAG 活跃分支提取与元数据汇总的唯一权威实现。
//!
//! # 设计定位
//! `medal-core::SessionState` 与 `medal-store` 都需要从只追加事件流中沿活跃分支推导
//! `model` / `title` / `thinking` / `todos` 与 [`SessionMeta`]。将算法沉淀到协议层后，
//! 彻底消除了两处独立实现之间的语义漂移。

use std::collections::HashMap;

use crate::id::{EntryId, SessionId};
use crate::policy::PolicyMode;
use crate::session::{EntryPayload, SessionEntry, SessionMeta, TodoItem};
use crate::text::first_text_preview;
use crate::thinking::ThinkingConfig;

/// 沿当前活跃分支从根到 `HEAD` 推导出的会话元数据快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveBranchMeta {
    /// 活跃分支最新生效的模型标识（取 `SessionCreated` 或最新 `ModelChanged`）。
    pub model: Option<String>,
    /// 活跃分支最新生效的 Provider 标识（取 `SessionCreated` 或最新 `ModelChanged`）。
    pub provider: Option<String>,
    /// 根节点固化的基础系统提示词。
    pub system_prompt: Option<String>,
    /// 创建会话时绑定的工作区根目录。
    pub workspace_root: Option<String>,
    /// 通过 `SessionRenamed` 显式设置的会话标题。
    pub title: Option<String>,
    /// 活跃分支上首条用户消息提炼的自动标题（最多 60 字符）。
    pub first_user_title: Option<String>,
    /// 活跃分支最新生效的推理/思考配置。
    pub thinking: Option<ThinkingConfig>,
    /// 活跃分支最新生效的策略模式。
    pub policy_mode: Option<PolicyMode>,
    /// 活跃分支最新的结构化任务清单。
    pub todos: Vec<TodoItem>,
}

/// 从按追加顺序排列的事件切片中提取当前活跃分支（从根到 `HEAD` 的正序节点列表）。
///
/// 内置环路检测；若存在 `BranchSwitched` 节点且目标节点存在，会将 `HEAD` 拨至目标节点。
pub fn extract_active_branch_entries(entries: &[SessionEntry]) -> Vec<&SessionEntry> {
    let mut by_id: HashMap<EntryId, &SessionEntry> = HashMap::with_capacity(entries.len());
    let mut head: Option<EntryId> = None;

    for entry in entries {
        by_id.insert(entry.id, entry);
        match &entry.payload {
            EntryPayload::BranchSwitched { target_entry_id }
                if by_id.contains_key(target_entry_id) =>
            {
                head = Some(*target_entry_id);
            }
            _ => {
                head = Some(entry.id);
            }
        }
    }

    let Some(mut cursor) = head else {
        return Vec::new();
    };
    // 回溯时消费节点，再次遇到同一 ID 即终止，无需额外的 visited 集合。
    let mut reversed = Vec::new();
    while let Some(entry) = by_id.remove(&cursor) {
        reversed.push(entry);
        match entry.parent_id {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    reversed.reverse();
    reversed
}

/// 从已排好序的活跃分支节点序列推导 [`ActiveBranchMeta`]。
pub fn derive_active_branch_meta<'a>(
    entries: impl IntoIterator<Item = &'a SessionEntry>,
) -> ActiveBranchMeta {
    let mut meta = ActiveBranchMeta::default();

    for entry in entries {
        match &entry.payload {
            EntryPayload::SessionCreated {
                model,
                provider,
                system_prompt,
                workspace_root,
                thinking,
                policy_mode,
            } => {
                meta.model = Some(model.clone());
                meta.provider.clone_from(provider);
                meta.system_prompt = Some(system_prompt.clone());
                meta.workspace_root.clone_from(workspace_root);
                if thinking.is_some() {
                    meta.thinking.clone_from(thinking);
                }
                if policy_mode.is_some() {
                    meta.policy_mode = *policy_mode;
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
                if let EntryPayload::ModelAndPolicyChanged { current_mode, .. } = &entry.payload {
                    meta.policy_mode = Some(*current_mode);
                }
                meta.model = Some(current.clone());
                if provider.is_some() {
                    meta.provider.clone_from(provider);
                } else if current != previous {
                    meta.provider = None;
                }
            }
            EntryPayload::PolicyModeChanged { current, .. } => {
                meta.policy_mode = Some(*current);
            }
            EntryPayload::SessionRenamed { title } => {
                meta.title = Some(title.clone());
            }
            EntryPayload::ThinkingChanged { thinking } => {
                meta.thinking = Some(thinking.clone());
            }
            EntryPayload::TodoListUpdated { items } => {
                meta.todos.clone_from(items);
            }
            EntryPayload::UserMessage { content } if meta.first_user_title.is_none() => {
                meta.first_user_title = first_text_preview(content, 60);
            }
            _ => {}
        }
    }

    meta
}

/// 从完整会话事件流构建 [`SessionMeta`]（基于活跃分支，隔离废弃分叉污染）。
pub fn build_session_meta(session_id: SessionId, entries: &[SessionEntry]) -> Option<SessionMeta> {
    build_session_meta_with_head(session_id, entries).map(|(meta, _)| meta)
}

/// 同一次活跃分支回溯中提取会话摘要和头节点，供增量索引校验后续事件的父节点。
pub fn build_session_meta_with_head(
    session_id: SessionId,
    entries: &[SessionEntry],
) -> Option<(SessionMeta, Option<EntryId>)> {
    let first = entries.first()?;
    let last = entries.last()?;

    let active_entries = extract_active_branch_entries(entries);
    let head = active_entries.last().map(|entry| entry.id);
    let meta = if active_entries.is_empty() {
        derive_active_branch_meta(entries.iter())
    } else {
        derive_active_branch_meta(active_entries)
    };

    let thinking_effort = meta
        .thinking
        .as_ref()
        .filter(|t| t.is_enabled())
        .and_then(|t| t.effort);

    let summary = SessionMeta {
        id: session_id,
        title: meta.title.or(meta.first_user_title),
        model: meta.model.unwrap_or_default(),
        provider: meta.provider,
        workspace_root: meta.workspace_root,
        policy_mode: meta.policy_mode,
        thinking_effort,
        created_at_ms: first.timestamp_ms,
        updated_at_ms: last.timestamp_ms,
        entry_count: entries.len(),
    };
    Some((summary, head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::ContentBlock;
    use crate::thinking::ReasoningEffort;

    #[test]
    fn active_branch_meta_isolates_abandoned_branches() {
        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Medium)),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let abandoned = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "old".to_owned(),
            },
        );
        let switched = SessionEntry::new(
            Some(root.id),
            300,
            EntryPayload::BranchSwitched {
                target_entry_id: root.id,
            },
        );
        let thinking = SessionEntry::new(
            Some(root.id),
            350,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            },
        );
        let user = SessionEntry::new(
            Some(thinking.id),
            400,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("active prompt")],
            },
        );

        let all = [root, abandoned, switched, thinking, user];
        let (switched_meta, head) = build_session_meta_with_head(sid, &all[..3]).unwrap();
        assert_eq!(head, Some(all[0].id));
        assert_eq!(switched_meta.title, None);
        assert_eq!(switched_meta.entry_count, 3);
        let active = extract_active_branch_entries(&all);
        let branch_meta = derive_active_branch_meta(active);
        assert_eq!(branch_meta.model.as_deref(), Some("claude-sonnet-5-6"));
        assert_eq!(branch_meta.title, None);
        assert_eq!(
            branch_meta.first_user_title.as_deref(),
            Some("active prompt")
        );
        assert!(branch_meta.thinking.is_some());

        let session_meta = build_session_meta(sid, &all).unwrap();
        assert_eq!(session_meta.title.as_deref(), Some("active prompt"));
        assert_eq!(session_meta.entry_count, 5);
    }

    #[test]
    fn cyclic_parents_are_visited_only_once() {
        let mut a = SessionEntry::new(None, 1, EntryPayload::SessionRenamed { title: "a".into() });
        let b = SessionEntry::new(
            Some(a.id),
            2,
            EntryPayload::SessionRenamed { title: "b".into() },
        );
        a.parent_id = Some(b.id);
        let entries = [a, b];
        assert_eq!(
            extract_active_branch_entries(&entries),
            [&entries[0], &entries[1]]
        );
    }
}
