//! `medal` 的事件溯源会话存储后端（Layer 2）。
//!
//! # 设计定位
//! 本 crate 向内实现 `medal_core::SessionStore` Port Trait，提供两种互补实现：
//! - [`JsonlSessionStore`]：面向生产持久化的只追加（Append-Only）JSONL 日志存储，支持
//!   `sync_data`/目录 `fsync` 刷盘、跨进程 OS 文件锁、sidecar 元数据索引缓存与崩溃截断/尾部 `\0` 块恢复；
//! - [`MemorySessionStore`]：面向单元测试、子代理或无磁盘场景的纯内存存储。

mod blob;
mod index;
mod jsonl;
mod memory;

use std::collections::{HashMap, HashSet};

use medal_protocol::{ContentBlock, EntryId, EntryPayload, SessionEntry, SessionId, SessionMeta};

pub use blob::{DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES, FileBlobStore, MemoryBlobStore, sha256_hex};
pub use jsonl::JsonlSessionStore;
pub use memory::MemorySessionStore;

/// 共享元数据排序辅助函数：按最近活跃时间倒序排列，便于展示最近会话。
pub(crate) fn sort_sessions_desc(metas: &mut [SessionMeta]) {
    metas.sort_by_key(|meta| std::cmp::Reverse(meta.updated_at_ms));
}

/// 共享元数据提取辅助函数：从会话事件流的**当前活跃分支**汇总 [`SessionMeta`]，避免废弃分叉污染模型/标题。
pub(crate) fn build_session_meta(
    session_id: SessionId,
    entries: &[SessionEntry],
) -> Option<SessionMeta> {
    build_session_meta_with_head(session_id, entries).map(|(meta, _)| meta)
}

/// 从会话事件流的当前活跃分支提取 [`SessionMeta`] 以及活跃分支头节点 ID（用于增量更新 sidecar 索引）。
pub(crate) fn build_session_meta_with_head(
    session_id: SessionId,
    entries: &[SessionEntry],
) -> Option<(SessionMeta, Option<EntryId>)> {
    let first = entries.first()?;
    let last = entries.last()?;

    let active_entries = extract_active_branch_entries(entries);
    let active_head = active_entries.last().map(|entry| entry.id);
    let source = if active_entries.is_empty() {
        entries.iter().collect::<Vec<_>>()
    } else {
        active_entries
    };

    let mut initial_model = String::new();
    let mut latest_model: Option<String> = None;
    let mut workspace_root: Option<String> = None;
    let mut explicit_title: Option<String> = None;
    let mut first_user_title: Option<String> = None;

    for entry in source {
        match &entry.payload {
            EntryPayload::SessionCreated {
                model,
                workspace_root: ws,
                ..
            } => {
                initial_model.clone_from(model);
                workspace_root.clone_from(ws);
            }
            EntryPayload::ModelChanged { current, .. } => {
                latest_model = Some(current.clone());
            }
            EntryPayload::SessionRenamed { title } => {
                explicit_title = Some(title.clone());
            }
            EntryPayload::UserMessage { content } if first_user_title.is_none() => {
                first_user_title = extract_title_from_blocks(content);
            }
            _ => {}
        }
    }

    Some((
        SessionMeta {
            id: session_id,
            title: explicit_title.or(first_user_title),
            model: latest_model.unwrap_or(initial_model),
            workspace_root,
            created_at_ms: first.timestamp_ms,
            updated_at_ms: last.timestamp_ms,
            entry_count: entries.len(),
        },
        active_head,
    ))
}

fn extract_active_branch_entries(entries: &[SessionEntry]) -> Vec<&SessionEntry> {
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
    let mut visited = HashSet::new();
    let mut reversed = Vec::new();
    while visited.insert(cursor) {
        let Some(&entry) = by_id.get(&cursor) else {
            break;
        };
        reversed.push(entry);
        match entry.parent_id {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    reversed.reverse();
    reversed
}

pub(crate) fn extract_title_from_blocks(blocks: &[ContentBlock]) -> Option<String> {
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if normalized.is_empty() {
                continue;
            }
            let mut chars = normalized.chars();
            let prefix: String = chars.by_ref().take(60).collect();
            return Some(if chars.next().is_some() {
                format!("{prefix}...")
            } else {
                prefix
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, EntryPayload};

    use super::*;

    #[test]
    fn build_session_meta_derives_model_and_title_from_active_branch_only() {
        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo".to_owned()),
            },
        );
        let abandoned_rename = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "abandoned title".to_owned(),
            },
        );
        let abandoned_model = SessionEntry::new(
            Some(abandoned_rename.id),
            210,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
            },
        );
        let switched = SessionEntry::new(
            Some(root.id),
            300,
            EntryPayload::BranchSwitched {
                target_entry_id: root.id,
            },
        );
        let active_user = SessionEntry::new(
            Some(root.id),
            400,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("active branch prompt")],
            },
        );

        let meta = build_session_meta(
            sid,
            &[
                root,
                abandoned_rename,
                abandoned_model,
                switched,
                active_user,
            ],
        )
        .unwrap();
        assert_eq!(meta.model, "claude-sonnet-5-6");
        assert_eq!(meta.title.as_deref(), Some("active branch prompt"));
        assert_eq!(meta.entry_count, 5);
    }
}
