//! `medal` 的事件溯源会话存储后端（Layer 2）。
//!
//! # 设计定位
//! 本 crate 向内实现 `medal_core::SessionStore` Port Trait，提供两种互补实现：
//! - [`JsonlSessionStore`]：面向生产持久化的只追加（Append-Only）JSONL 日志存储，支持
//!   `sync_data` 刷盘、按会话串行写入锁与崩溃截断尾行恢复；
//! - [`MemorySessionStore`]：面向单元测试、子代理或无磁盘场景的纯内存存储。

mod blob;
mod jsonl;
mod memory;

use medal_protocol::{SessionEntry, SessionId, SessionMeta};

pub use blob::{DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES, FileBlobStore, MemoryBlobStore, sha256_hex};
pub use jsonl::JsonlSessionStore;
pub use memory::MemorySessionStore;

/// 共享元数据排序辅助函数：按最近活跃时间倒序排列，便于展示最近会话。
pub(crate) fn sort_sessions_desc(metas: &mut [SessionMeta]) {
    metas.sort_by_key(|meta| std::cmp::Reverse(meta.updated_at_ms));
}

/// 共享元数据提取辅助函数：委托协议层权威实现，从当前活跃分支汇总 [`SessionMeta`]。
pub(crate) fn build_session_meta(
    session_id: SessionId,
    entries: &[SessionEntry],
) -> Option<SessionMeta> {
    medal_protocol::build_session_meta(session_id, entries)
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
