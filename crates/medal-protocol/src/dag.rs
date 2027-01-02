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

/// 快速判断事件流是否为严格线性单链（无分叉、无 `BranchSwitched`、严格递增 ID 保证无重复与无环）。
fn is_strictly_linear(entries: &[SessionEntry]) -> bool {
    let Some(first) = entries.first() else {
        return true;
    };
    if first.parent_id.is_some() || matches!(first.payload, EntryPayload::BranchSwitched { .. }) {
        return false;
    }
    // 逆序检查：分叉或 BranchSwitched 通常出现在会话尾部，可更快提前退出。
    for pair in entries.windows(2).rev() {
        let prev = &pair[0];
        let curr = &pair[1];
        if curr.parent_id != Some(prev.id)
            || curr.id <= prev.id
            || matches!(curr.payload, EntryPayload::BranchSwitched { .. })
        {
            return false;
        }
    }
    true
}

/// 从按追加顺序排列的事件切片中提取当前活跃分支（从根到 `HEAD` 的正序节点列表）。
///
/// 内置环路检测；若存在 `BranchSwitched` 节点且目标节点存在，会将 `HEAD` 拨至目标节点。
pub fn extract_active_branch_entries(entries: &[SessionEntry]) -> Vec<&SessionEntry> {
    if entries.is_empty() {
        return Vec::new();
    }
    if is_strictly_linear(entries) {
        return entries.iter().collect();
    }
    extract_active_branch_entries_general(entries)
}

fn extract_active_branch_entries_general(entries: &[SessionEntry]) -> Vec<&SessionEntry> {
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
    let mut reversed = Vec::with_capacity(entries.len().min(1024));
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

#[derive(Default)]
struct BorrowedBranchMeta<'a> {
    model: Option<&'a str>,
    provider: Option<&'a str>,
    system_prompt: Option<&'a str>,
    workspace_root: Option<&'a str>,
    title: Option<&'a str>,
    first_user_title: Option<String>,
    thinking: Option<&'a ThinkingConfig>,
    policy_mode: Option<PolicyMode>,
    todos: Option<&'a [TodoItem]>,
}

fn scan_borrowed_branch_meta<'a>(
    entries: impl IntoIterator<Item = &'a SessionEntry>,
) -> BorrowedBranchMeta<'a> {
    let mut meta = BorrowedBranchMeta::default();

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
                meta.model = Some(model.as_str());
                meta.provider = provider.as_deref();
                meta.system_prompt = Some(system_prompt.as_str());
                meta.workspace_root = workspace_root.as_deref();
                if let Some(thinking) = thinking {
                    meta.thinking = Some(thinking);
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
                meta.model = Some(current.as_str());
                if let Some(provider) = provider {
                    meta.provider = Some(provider.as_str());
                } else if current != previous {
                    meta.provider = None;
                }
            }
            EntryPayload::PolicyModeChanged { current, .. } => {
                meta.policy_mode = Some(*current);
            }
            EntryPayload::SessionRenamed { title } => {
                meta.title = Some(title.as_str());
            }
            EntryPayload::ThinkingChanged { thinking } => {
                meta.thinking = Some(thinking);
            }
            EntryPayload::TodoListUpdated { items } => {
                meta.todos = Some(items.as_slice());
            }
            EntryPayload::UserMessage { content } if meta.first_user_title.is_none() => {
                meta.first_user_title = first_text_preview(content, 60);
            }
            _ => {}
        }
    }

    meta
}

/// 从已排好序的活跃分支节点序列推导 [`ActiveBranchMeta`]。
pub fn derive_active_branch_meta<'a>(
    entries: impl IntoIterator<Item = &'a SessionEntry>,
) -> ActiveBranchMeta {
    let meta = scan_borrowed_branch_meta(entries);
    ActiveBranchMeta {
        model: meta.model.map(str::to_owned),
        provider: meta.provider.map(str::to_owned),
        system_prompt: meta.system_prompt.map(str::to_owned),
        workspace_root: meta.workspace_root.map(str::to_owned),
        title: meta.title.map(str::to_owned),
        first_user_title: meta.first_user_title,
        thinking: meta.thinking.cloned(),
        policy_mode: meta.policy_mode,
        todos: meta.todos.map(<[TodoItem]>::to_vec).unwrap_or_default(),
    }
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

    let (meta, head) = if is_strictly_linear(entries) {
        (scan_borrowed_branch_meta(entries.iter()), Some(last.id))
    } else {
        let active_entries = extract_active_branch_entries_general(entries);
        let head = active_entries.last().map(|entry| entry.id);
        let meta = if active_entries.is_empty() {
            scan_borrowed_branch_meta(entries.iter())
        } else {
            scan_borrowed_branch_meta(active_entries)
        };
        (meta, head)
    };

    let thinking_effort = meta
        .thinking
        .filter(|t| t.is_enabled())
        .and_then(|t| t.effort);

    let summary = SessionMeta {
        id: session_id,
        title: meta.title.map(str::to_owned).or(meta.first_user_title),
        model: meta.model.map(str::to_owned).unwrap_or_default(),
        provider: meta.provider.map(str::to_owned),
        workspace_root: meta.workspace_root.map(str::to_owned),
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

    #[test]
    fn non_monotonic_and_duplicate_ids_fall_back_safely() {
        use uuid::Uuid;

        let sid = SessionId::new();
        let high = EntryId::from_uuid(Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0002));
        let low = EntryId::from_uuid(Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001));
        let mut root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "m1".into(),
                provider: None,
                system_prompt: "sys".into(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        root.id = high;
        let mut child = SessionEntry::new(
            Some(high),
            200,
            EntryPayload::SessionRenamed {
                title: "renamed".into(),
            },
        );
        child.id = low;
        let entries = [root, child];
        assert!(!is_strictly_linear(&entries));
        let active = extract_active_branch_entries(&entries);
        assert_eq!(active, [&entries[0], &entries[1]]);
        let (meta, head) = build_session_meta_with_head(sid, &entries).unwrap();
        assert_eq!(head, Some(low));
        assert_eq!(meta.title.as_deref(), Some("renamed"));

        // Duplicate ID overwriting root must not take the linear fast path.
        let mut dup = entries[1].clone();
        dup.id = high;
        dup.parent_id = Some(low);
        let with_dup = [entries[0].clone(), entries[1].clone(), dup];
        assert!(!is_strictly_linear(&with_dup));
        let active_dup = extract_active_branch_entries(&with_dup);
        assert_eq!(active_dup.len(), 2);
    }

    #[test]
    #[ignore = "micro-benchmark; run with --release -- --ignored --nocapture"]
    #[allow(clippy::too_many_lines)]
    fn bench_dag_extract_and_meta() {
        use std::hint::black_box;
        use std::time::Instant;

        use crate::session::{TodoItem, TodoStatus};

        let sid = SessionId::new();
        let mut linear = Vec::with_capacity(10_000);
        let root = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "System prompt instructions.\n".repeat(1_000),
                workspace_root: Some("/repo/medal".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Medium)),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let mut head = root.id;
        linear.push(root);
        for i in 1..10_000_i64 {
            let payload = if i % 100 == 0 {
                EntryPayload::TodoListUpdated {
                    items: (0..10)
                        .map(|j| TodoItem {
                            id: j.to_string(),
                            content: format!("Task item {i}-{j} with detailed description"),
                            status: TodoStatus::InProgress,
                        })
                        .collect(),
                }
            } else if i % 500 == 0 {
                EntryPayload::ModelChanged {
                    previous: "claude-sonnet-5-6".to_owned(),
                    current: format!("model-v{i}"),
                    provider: Some("anthropic".to_owned()),
                }
            } else if i % 700 == 0 {
                EntryPayload::SessionRenamed {
                    title: format!("Session title {i}"),
                }
            } else {
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text(format!("message {i}"))],
                }
            };
            let entry = SessionEntry::new(Some(head), 1_000 + i, payload);
            head = entry.id;
            linear.push(entry);
        }

        let mut branched = linear.clone();
        let fork_target = branched[5_000].id;
        let sw = SessionEntry::new(
            Some(head),
            20_000,
            EntryPayload::BranchSwitched {
                target_entry_id: fork_target,
            },
        );
        branched.push(sw);
        let mut bhead = fork_target;
        for i in 0..200_i64 {
            let entry = SessionEntry::new(
                Some(bhead),
                20_001 + i,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text(format!("branch msg {i}"))],
                },
            );
            bhead = entry.id;
            branched.push(entry);
        }

        let bench = |name: &str, f: &dyn Fn()| {
            let mut times = Vec::new();
            for run in 0..22 {
                let start = Instant::now();
                f();
                let elapsed = start.elapsed();
                if run > 0 {
                    times.push(elapsed);
                }
            }
            times.sort_unstable();
            println!(
                "{name}: p50_us={} p95_us={}",
                times[times.len() / 2].as_micros(),
                times[(times.len() * 95) / 100].as_micros(),
            );
        };

        bench("dag_extract_linear_10k", &|| {
            let res = extract_active_branch_entries(&linear);
            black_box(res.len());
        });
        bench("dag_build_meta_linear_10k", &|| {
            let res = build_session_meta_with_head(sid, &linear);
            black_box(res);
        });
        bench("dag_extract_branched_10k", &|| {
            let res = extract_active_branch_entries(&branched);
            black_box(res.len());
        });
        bench("dag_build_meta_branched_10k", &|| {
            let res = build_session_meta_with_head(sid, &branched);
            black_box(res);
        });
    }
}
