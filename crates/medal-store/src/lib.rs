//! `medal` 的事件溯源会话存储后端（Layer 2）。
//!
//! # 设计定位
//! 本 crate 向内实现 `medal_core::SessionStore` Port Trait，提供两种互补实现：
//! - [`JsonlSessionStore`]：面向生产持久化的只追加（Append-Only）JSONL 日志存储，支持
//!   `sync_data` 刷盘、按会话串行写入锁与崩溃截断尾行恢复；
//! - [`MemorySessionStore`]：面向单元测试、子代理或无磁盘场景的纯内存存储。

mod jsonl;
mod memory;

use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId, SessionMeta};

pub use jsonl::JsonlSessionStore;
pub use memory::MemorySessionStore;

/// 共享元数据排序辅助函数：按最近活跃时间倒序排列，便于展示最近会话。
pub(crate) fn sort_sessions_desc(metas: &mut [SessionMeta]) {
    metas.sort_by_key(|meta| std::cmp::Reverse(meta.updated_at_ms));
}

/// 共享元数据提取辅助函数：从会话事件流中汇总 [`SessionMeta`]（避免各后端重复提取逻辑）。
pub(crate) fn build_session_meta(
    session_id: SessionId,
    entries: &[SessionEntry],
) -> Option<SessionMeta> {
    let first = entries.first()?;
    let last = entries.last()?;

    let mut initial_model = String::new();
    let mut latest_model: Option<String> = None;
    let mut workspace_root: Option<String> = None;
    let mut explicit_title: Option<String> = None;
    let mut first_user_title: Option<String> = None;

    for entry in entries {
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

    Some(SessionMeta {
        id: session_id,
        title: explicit_title.or(first_user_title),
        model: latest_model.unwrap_or(initial_model),
        workspace_root,
        created_at_ms: first.timestamp_ms,
        updated_at_ms: last.timestamp_ms,
        entry_count: entries.len(),
    })
}

fn extract_title_from_blocks(blocks: &[ContentBlock]) -> Option<String> {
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
