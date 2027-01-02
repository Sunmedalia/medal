use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use medal_core::{SessionStore, StoreError};
use medal_protocol::{
    ContentBlock, EntryPayload, PROTOCOL_SCHEMA_VERSION, SessionEntry, SessionId,
};
use tempfile::tempdir;
use tokio::fs;

use super::JsonlSessionStore;
use crate::blob::DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES;
use crate::index::{INDEX_FILE_NAME, SessionIndex, session_file_key};

impl JsonlSessionStore {
    fn parse_count(&self) -> usize {
        self.parse_count.load(Ordering::Relaxed)
    }

    fn reset_parse_count(&self) {
        self.parse_count.store(0, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn jsonl_store_round_trip_and_lists_sessions() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let s1 = SessionId::new();
    let s2 = SessionId::new();

    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-4".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some("/tmp/repo-a".to_owned()),
            thinking: None,
            policy_mode: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        1_500,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("build medal harness")],
        },
    );
    let s2_root = SessionEntry::new(
        None,
        2_000,
        EntryPayload::SessionCreated {
            model: "gpt-4.1".to_owned(),
            provider: Some("openai".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );

    store.append(&s1, &e1).await.unwrap();
    store.append(&s1, &e2).await.unwrap();
    store.append(&s2, &s2_root).await.unwrap();

    let loaded = store.load_entries(&s1).await.unwrap();
    assert_eq!(loaded, vec![e1, e2]);

    let sessions = store.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].id, s2);
    assert_eq!(sessions[1].id, s1);
    assert_eq!(sessions[1].title.as_deref(), Some("build medal harness"));
}

#[tokio::test]
async fn jsonl_store_recovers_truncated_tail_but_rejects_middle_corruption() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();

    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "m".to_owned(),
            provider: None,
            system_prompt: "s".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("hello")],
        },
    );

    store.append(&sid, &e1).await.unwrap();
    // 模拟进程掉电留下半条残缺 JSON 行
    let path = store.session_file_path(&sid);
    let mut raw = fs::read_to_string(&path).await.unwrap();
    raw.push_str(r#"{"schema_version":1,"id":"broken"#);
    fs::write(&path, &raw).await.unwrap();

    let recovered = store.load_entries(&sid).await.unwrap();
    assert_eq!(recovered, vec![e1.clone()]);

    // 关闭尾部恢复开关则严格报错
    let strict_store = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
    assert!(matches!(
        strict_store.load_entries(&sid).await,
        Err(StoreError::CorruptedLog { line: 2, .. })
    ));

    assert!(strict_store.append(&sid, &e2).await.is_err());
    store.append(&sid, &e2).await.unwrap();
    assert_eq!(
        strict_store.load_entries(&sid).await.unwrap(),
        vec![e1.clone(), e2.clone()]
    );

    let valid = serde_json::to_vec(&e1).unwrap();
    let mut broken = valid.clone();
    broken.extend_from_slice(b"\n{\"schema_version\":1,\"id\":\"\xe4\xb8");
    for input in [valid, broken] {
        fs::write(&path, input).await.unwrap();
        assert_eq!(store.load_entries(&sid).await.unwrap(), vec![e1.clone()]);
        store.append(&sid, &e2).await.unwrap();
        assert_eq!(
            strict_store.load_entries(&sid).await.unwrap(),
            vec![e1.clone(), e2.clone()]
        );
    }

    // 中间行损坏即使开启尾部恢复也必须报错
    let mut with_middle_corruption = serde_json::to_string(&e1).unwrap();
    with_middle_corruption.push('\n');
    with_middle_corruption.push_str("corrupted-middle-line\n");
    with_middle_corruption.push_str(&serde_json::to_string(&e2).unwrap());
    with_middle_corruption.push('\n');
    fs::write(&path, with_middle_corruption).await.unwrap();

    assert!(matches!(
        store.load_entries(&sid).await,
        Err(StoreError::CorruptedLog { line: 2, .. })
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn jsonl_store_recovers_trailing_nul_blocks_and_partial_json_nul_tail() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let strict_store = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
    let sid = SessionId::new();

    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-4".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("after power loss")],
        },
    );
    let valid_line = format!("{}\n", serde_json::to_string(&e1).unwrap());
    let path = store.session_file_path(&sid);

    let nul_cases: Vec<Vec<u8>> = vec![
        // 1. 纯 NUL 零字节块尾
        [valid_line.as_bytes(), &[0u8; 4096]].concat(),
        // 2. 部分 JSON + NUL 尾
        [
            valid_line.as_bytes(),
            br#"{"schema_version":1,"id":"partial"#,
            &[0u8; 1024],
        ]
        .concat(),
        // 3. UTF-8 字符截断 + NUL 尾
        [
            valid_line.as_bytes(),
            b"{\"schema_version\":1,\"id\":\"\xe4\xb8",
            &[0u8; 512],
        ]
        .concat(),
        // 4. 仅含空白后跟全 NUL 尾
        [valid_line.as_bytes(), b"   \0\0\0\0"].concat(),
    ];

    for corrupted in nul_cases {
        fs::write(&path, &corrupted).await.unwrap();

        // 容错模式下可读出完整前缀，且严格模式下拒绝
        assert_eq!(store.load_entries(&sid).await.unwrap(), vec![e1.clone()]);
        assert!(matches!(
            strict_store.load_entries(&sid).await,
            Err(StoreError::CorruptedLog { line: 2, .. })
        ));

        // 追加新记录时将尾部 NUL 块截断回上一个合法换行边界，随后严格模式可读通
        store.append(&sid, &e2).await.unwrap();
        assert_eq!(
            strict_store.load_entries(&sid).await.unwrap(),
            vec![e1.clone(), e2.clone()]
        );
    }

    // 5. 完整合法的 SessionEntry 后仅跟纯 NUL 字节块时必须恢复该条目（而非静默删除！），
    // 并在下次追加时仅截断 NUL 后缀并补齐换行符
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("after recovered nul entry")],
        },
    );
    let valid_before_nul = [
        valid_line.as_bytes(),
        serde_json::to_string(&e2).unwrap().as_bytes(),
        &[0u8; 512],
    ]
    .concat();
    fs::write(&path, &valid_before_nul).await.unwrap();
    assert_eq!(
        store.load_entries(&sid).await.unwrap(),
        vec![e1.clone(), e2.clone()]
    );
    store.append(&sid, &e3).await.unwrap();
    assert_eq!(
        strict_store.load_entries(&sid).await.unwrap(),
        vec![e1.clone(), e2.clone(), e3.clone()]
    );

    // 6. NUL 之后若出现任何非 NUL 字节（非掉电尾部清零块），必须上报 CorruptedLog 而非静默吞掉
    for non_zero_after_nul in [
        [valid_line.as_bytes(), b"\0\0\0{\"schema_version\":1"].concat(),
        [
            valid_line.as_bytes(),
            serde_json::to_string(&e2).unwrap().as_bytes(),
            b"\0\0trailing-garbage",
        ]
        .concat(),
    ] {
        fs::write(&path, &non_zero_after_nul).await.unwrap();
        assert!(matches!(
            store.load_entries(&sid).await,
            Err(StoreError::CorruptedLog { line: 2, .. })
        ));
    }

    // 文件仅含纯 NUL 块（首条写入前掉电）也可干净截断恢复
    fs::write(&path, vec![0u8; 512]).await.unwrap();
    assert_eq!(store.load_entries(&sid).await.unwrap().len(), 0);
    store.append(&sid, &e1).await.unwrap();
    assert_eq!(
        strict_store.load_entries(&sid).await.unwrap(),
        vec![e1.clone()]
    );

    // 中间行含 NUL 且以换行结束时绝不静默跳过
    let mid_nul = [
        valid_line.as_bytes(),
        b"\0\0\0\n",
        serde_json::to_string(&e2).unwrap().as_bytes(),
        b"\n",
    ]
    .concat();
    fs::write(&path, mid_nul).await.unwrap();
    assert!(matches!(
        store.load_entries(&sid).await,
        Err(StoreError::CorruptedLog { line: 2, .. })
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn list_sessions_uses_index_cache_and_updates_on_change_or_removal() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let s1 = SessionId::new();
    let s2 = SessionId::new();

    let s1_e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "m1".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: Some("/repo/one".to_owned()),
            thinking: None,
            policy_mode: None,
        },
    );
    let s2_e1 = SessionEntry::new(
        None,
        2_000,
        EntryPayload::SessionCreated {
            model: "m2".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: Some("/repo/two".to_owned()),
            thinking: None,
            policy_mode: None,
        },
    );

    // 直接写盘（模拟历史目录尚未生成 index.json）
    fs::write(
        store.session_file_path(&s1),
        format!("{}\n", serde_json::to_string(&s1_e1).unwrap()),
    )
    .await
    .unwrap();
    fs::write(
        store.session_file_path(&s2),
        format!("{}\n", serde_json::to_string(&s2_e1).unwrap()),
    )
    .await
    .unwrap();

    let index_path = dir.path().join(INDEX_FILE_NAME);
    assert!(!index_path.exists());

    // 首次 list_sessions：冷缓存解析 2 个文件并落盘 index.json
    store.reset_parse_count();
    let first = store.list_sessions().await.unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(store.parse_count(), 2);
    assert!(index_path.exists());

    // 第二次 list_sessions：全部命中 index.json，零文件解析
    store.reset_parse_count();
    let second = store.list_sessions().await.unwrap();
    assert_eq!(second, first);
    assert_eq!(store.parse_count(), 0);

    // 外部修改 s1.jsonl 后：仅重解析变更的 s1，s2 依然命中缓存
    let s1_e2 = SessionEntry::new(
        Some(s1_e1.id),
        3_000,
        EntryPayload::SessionRenamed {
            title: "updated externally".to_owned(),
        },
    );
    let updated_raw = format!(
        "{}\n{}\n",
        serde_json::to_string(&s1_e1).unwrap(),
        serde_json::to_string(&s1_e2).unwrap()
    );
    fs::write(store.session_file_path(&s1), updated_raw)
        .await
        .unwrap();

    store.reset_parse_count();
    let third = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 1);
    assert_eq!(third.len(), 2);
    assert_eq!(third[0].id, s1);
    assert_eq!(third[0].title.as_deref(), Some("updated externally"));
    assert_eq!(third[0].entry_count, 2);

    // 再次调用 list_sessions：更新后也全部命中缓存
    store.reset_parse_count();
    let fourth = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    assert_eq!(fourth, third);

    // 通过 store.append() 追加：增量刷新 index.json，下次 list_sessions 零解析即得最新元数据
    let s2_e2 = SessionEntry::new(
        Some(s2_e1.id),
        4_000,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("appended fresh title")],
        },
    );
    store.reset_parse_count();
    store.append(&s2, &s2_e2).await.unwrap();
    let fifth = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    assert_eq!(fifth[0].id, s2);
    assert_eq!(fifth[0].title.as_deref(), Some("appended fresh title"));
    assert_eq!(fifth[0].entry_count, 2);

    // 删除 s1.jsonl：list_sessions 从结果和 index.json 中同步清理已删会话
    fs::remove_file(store.session_file_path(&s1)).await.unwrap();
    store.reset_parse_count();
    let sixth = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    assert_eq!(sixth.len(), 1);
    assert_eq!(sixth[0].id, s2);

    let on_disk_index: SessionIndex =
        serde_json::from_slice(&fs::read(&index_path).await.unwrap()).unwrap();
    assert_eq!(on_disk_index.entries.len(), 1);
    assert!(on_disk_index.entries.contains_key(&session_file_key(&s2)));
    assert!(!on_disk_index.entries.contains_key(&session_file_key(&s1)));
}

#[tokio::test]
async fn list_sessions_rebuilds_corrupted_or_outdated_index_gracefully() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();
    let root = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "m1".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    store.append(&sid, &root).await.unwrap();

    let index_path = dir.path().join(INDEX_FILE_NAME);
    fs::write(&index_path, b"{not-valid-json").await.unwrap();

    store.reset_parse_count();
    let rebuilt = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 1);
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(rebuilt[0].id, sid);

    // 重建后的 index.json 可供下次命中缓存
    store.reset_parse_count();
    let cached = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    assert_eq!(cached, rebuilt);

    // 未来版本索引同样优雅回退重建
    fs::write(&index_path, br#"{"version":99,"entries":{}}"#)
        .await
        .unwrap();
    store.reset_parse_count();
    let upgraded = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 1);
    assert_eq!(upgraded, rebuilt);
}

#[tokio::test]
async fn append_invalidates_index_on_branch_switch_so_list_reflects_active_branch() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();

    let root = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "model-a".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let abandoned_rename = SessionEntry::new(
        Some(root.id),
        200,
        EntryPayload::SessionRenamed {
            title: "abandoned branch title".to_owned(),
        },
    );
    let abandoned_model = SessionEntry::new(
        Some(abandoned_rename.id),
        210,
        EntryPayload::ModelChanged {
            previous: "model-a".to_owned(),
            current: "model-b".to_owned(),
            provider: None,
        },
    );
    store.append(&sid, &root).await.unwrap();
    store.append(&sid, &abandoned_rename).await.unwrap();
    store.append(&sid, &abandoned_model).await.unwrap();

    let before_switch = store.list_sessions().await.unwrap();
    assert_eq!(before_switch[0].model, "model-b");
    assert_eq!(
        before_switch[0].title.as_deref(),
        Some("abandoned branch title")
    );

    let switch = SessionEntry::new(
        Some(root.id),
        300,
        EntryPayload::BranchSwitched {
            target_entry_id: root.id,
        },
    );
    store.append(&sid, &switch).await.unwrap();

    // BranchSwitched 失效单条缓存，list_sessions 重算活跃分支后回到 model-a 与空标题
    store.reset_parse_count();
    let after_switch = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 1);
    assert_eq!(after_switch[0].model, "model-a");
    assert_eq!(after_switch[0].title, None);
    assert_eq!(after_switch[0].entry_count, 4);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn list_sessions_skips_corrupted_and_incompatible_files_without_failing() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());

    let healthy_a = SessionId::new();
    let healthy_b = SessionId::new();
    let mid_corrupt = SessionId::new();
    let future_schema = SessionId::new();
    let unknown_payload = SessionId::new();

    let e_a = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "m-a".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let e_b = SessionEntry::new(
        None,
        2_000,
        EntryPayload::SessionCreated {
            model: "m-b".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );

    store.append(&healthy_a, &e_a).await.unwrap();
    store.append(&healthy_b, &e_b).await.unwrap();

    // 1. 中间行损坏
    let bad_mid = format!(
        "{}\nnot-valid-json\n{}\n",
        serde_json::to_string(&e_a).unwrap(),
        serde_json::to_string(&e_b).unwrap()
    );
    fs::write(store.session_file_path(&mid_corrupt), bad_mid)
        .await
        .unwrap();

    // 2. 不兼容的未来 schema_version
    let mut future_entry = e_a.clone();
    future_entry.schema_version = PROTOCOL_SCHEMA_VERSION + 99;
    fs::write(
        store.session_file_path(&future_schema),
        format!("{}\n", serde_json::to_string(&future_entry).unwrap()),
    )
    .await
    .unwrap();

    // 3. 未知事件变体（高版本协议字段）
    let unknown_json = format!(
        r#"{{"schema_version":1,"id":"{}","timestamp_ms":3000,"payload":{{"kind":"future_event_v99"}}}}"#,
        e_a.id
    );
    fs::write(
        store.session_file_path(&unknown_payload),
        format!("{unknown_json}\n"),
    )
    .await
    .unwrap();

    // 单独读取损坏/不兼容文件仍严格报错
    assert!(matches!(
        store.load_entries(&mid_corrupt).await,
        Err(StoreError::CorruptedLog { line: 2, .. })
    ));
    assert!(matches!(
        store.load_entries(&future_schema).await,
        Err(StoreError::CorruptedLog { line: 1, .. })
    ));
    assert!(matches!(
        store.load_entries(&unknown_payload).await,
        Err(StoreError::CorruptedLog { line: 1, .. })
    ));

    // 但 list_sessions() 跳过全部异常文件，正常返回健康会话
    store.reset_parse_count();
    let listed = store.list_sessions().await.unwrap();
    let ids: Vec<SessionId> = listed.iter().map(|m| m.id).collect();
    assert_eq!(ids, vec![healthy_b, healthy_a]);
    assert!(store.parse_count() >= 3);

    // 负缓存命中：再次调用 list_sessions() 时不再重复解析未变化的损坏/未来 schema 文件
    store.reset_parse_count();
    let listed_again = store.list_sessions().await.unwrap();
    assert_eq!(listed_again, listed);
    assert_eq!(
        store.parse_count(),
        0,
        "negative cache should skip re-parsing unchanged corrupted/incompatible files"
    );

    // 一旦异常文件被修复（FileStamp 变化），应重新解析并恢复展示
    let repaired_entry = SessionEntry::new(
        None,
        3_000,
        EntryPayload::SessionCreated {
            model: "m-repaired".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    fs::write(
        store.session_file_path(&mid_corrupt),
        format!("{}\n", serde_json::to_string(&repaired_entry).unwrap()),
    )
    .await
    .unwrap();
    store.reset_parse_count();
    let after_repair = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 1);
    let after_ids: Vec<SessionId> = after_repair.iter().map(|m| m.id).collect();
    assert_eq!(after_ids, vec![mid_corrupt, healthy_b, healthy_a]);
}

#[tokio::test]
async fn concurrent_multi_handle_appends_are_serialized_by_os_file_lock() {
    let dir = tempdir().unwrap();
    let sid = SessionId::new();

    // 预先写入含尾部 NUL 块的初始日志，验证并发多句柄下尾部恢复与追加不会相互破坏
    let root = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-4".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let init_store = JsonlSessionStore::new(dir.path());
    init_store.append(&sid, &root).await.unwrap();
    let path = init_store.session_file_path(&sid);
    let mut with_nul = fs::read(&path).await.unwrap();
    with_nul.extend_from_slice(&[0u8; 256]);
    fs::write(&path, with_nul).await.unwrap();

    // 8 个彼此独立的 JsonlSessionStore 实例（不共享进程内 session_locks），完全依赖 OS fd-lock 串行化
    let handle_count = 8usize;
    let entries_per_handle = 10usize;
    let mut tasks = Vec::new();
    for worker in 0..handle_count {
        let root_path = dir.path().to_path_buf();
        let parent_id = root.id;
        tasks.push(tokio::spawn(async move {
            let store = JsonlSessionStore::new(&root_path);
            for seq in 0..entries_per_handle {
                let entry = SessionEntry::new(
                    Some(parent_id),
                    1_000 + i64::try_from(worker * 100 + seq).unwrap(),
                    EntryPayload::UserMessage {
                        content: vec![ContentBlock::text(format!(
                            "worker-{worker}-seq-{seq}-{}",
                            "x".repeat(256)
                        ))],
                    },
                );
                store.append(&sid, &entry).await.unwrap();
                if seq % 3 == 0 {
                    let snapshot = store.load_entries(&sid).await.unwrap();
                    assert_ne!(snapshot.len(), 0);
                }
            }
        }));
    }

    for task in tasks {
        task.await.unwrap();
    }

    let strict_verifier = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
    let all_entries = strict_verifier.load_entries(&sid).await.unwrap();
    assert_eq!(all_entries.len(), 1 + handle_count * entries_per_handle);
    assert_eq!(all_entries[0], root);

    let metas = strict_verifier.list_sessions().await.unwrap();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].id, sid);
    assert_eq!(metas[0].entry_count, 1 + handle_count * entries_per_handle);
}

#[tokio::test]
async fn session_locks_weak_map_reclaims_unused_entries() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());

    let mut held_ids = Vec::new();
    for _ in 0..20 {
        let sid = SessionId::new();
        let entry = SessionEntry::new(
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
        store.append(&sid, &entry).await.unwrap();
        held_ids.push(sid);
    }

    // 所有 append 返回后不再持有任何 Arc<Mutex<()>>，所有 Weak 均已失效
    {
        let map = store.session_locks.lock().await;
        assert!(map.values().all(|w| w.upgrade().is_none()));
    }

    // 下一次获取任意新会话锁时自动清理已失效条目，map 仅保留当前活跃条目
    let active_sid = SessionId::new();
    let active_guard = store.lock_for(active_sid).await;
    {
        let map = store.session_locks.lock().await;
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&active_sid));
        assert!(map.get(&active_sid).and_then(Weak::upgrade).is_some());
    }

    // 同会话并发持有时复用同一把锁
    let same_guard = store.lock_for(active_sid).await;
    assert!(Arc::ptr_eq(&active_guard, &same_guard));
    drop(same_guard);
    drop(active_guard);

    let next_sid = SessionId::new();
    let _next_guard = store.lock_for(next_sid).await;
    {
        let map = store.session_locks.lock().await;
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&next_sid));
        assert!(!map.contains_key(&active_sid));
    }
}

#[tokio::test]
async fn missing_session_and_empty_dir_behave_cleanly() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path().join("nonexistent"));

    assert_eq!(store.list_sessions().await.unwrap(), Vec::new());
    assert!(matches!(
        store.load_entries(&SessionId::new()).await,
        Err(StoreError::SessionNotFound(_))
    ));
}

#[tokio::test]
async fn combined_change_matches_incremental_index_and_replay() {
    use medal_protocol::PolicyMode;
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();
    let root = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "shared-model".into(),
            provider: Some("old".into()),
            system_prompt: "sys".into(),
            workspace_root: None,
            thinking: None,
            policy_mode: Some(PolicyMode::Standard),
        },
    );
    let change = SessionEntry::new(
        Some(root.id),
        200,
        EntryPayload::ModelAndPolicyChanged {
            previous: "shared-model".into(),
            current: "shared-model".into(),
            provider: Some("new".into()),
            previous_mode: PolicyMode::Standard,
            current_mode: PolicyMode::Plan,
        },
    );
    store.append(&sid, &root).await.unwrap();
    store.append(&sid, &change).await.unwrap();
    store.reset_parse_count();
    let indexed = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    let entries = store.load_entries(&sid).await.unwrap();
    assert_eq!(entries, vec![root, change]);
    let meta = medal_protocol::build_session_meta(sid, &entries).unwrap();
    assert_eq!(meta.provider.as_deref(), Some("new"));
    assert_eq!(meta.policy_mode, Some(PolicyMode::Plan));
    assert_eq!(indexed, vec![meta]);
}

#[tokio::test]
async fn session_meta_tracks_latest_model_rename_and_workspace_root() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();

    let e1 = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some("/work/medal".to_owned()),
            thinking: Some(medal_protocol::ThinkingConfig::adaptive(
                medal_protocol::ReasoningEffort::Medium,
            )),
            policy_mode: Some(medal_protocol::PolicyMode::Standard),
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        200,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("initial prompt")],
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        300,
        EntryPayload::ModelChanged {
            previous: "claude-sonnet-5-6".to_owned(),
            current: "gpt-6.3-astra".to_owned(),
            provider: Some("openai".to_owned()),
        },
    );
    let e4 = SessionEntry::new(
        Some(e3.id),
        400,
        EntryPayload::SessionRenamed {
            title: "custom session title".to_owned(),
        },
    );
    let e5 = SessionEntry::new(
        Some(e4.id),
        500,
        EntryPayload::PolicyModeChanged {
            previous: medal_protocol::PolicyMode::Standard,
            current: medal_protocol::PolicyMode::AutoEdit,
        },
    );
    let e6 = SessionEntry::new(
        Some(e5.id),
        600,
        EntryPayload::ThinkingChanged {
            thinking: medal_protocol::ThinkingConfig::adaptive(
                medal_protocol::ReasoningEffort::High,
            ),
        },
    );
    for e in [&e1, &e2, &e3, &e4, &e5, &e6] {
        store.append(&sid, e).await.unwrap();
    }

    store.reset_parse_count();
    let metas = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].model, "gpt-6.3-astra");
    assert_eq!(metas[0].provider.as_deref(), Some("openai"));
    assert_eq!(
        metas[0].policy_mode,
        Some(medal_protocol::PolicyMode::AutoEdit)
    );
    assert_eq!(
        metas[0].thinking_effort,
        Some(medal_protocol::ReasoningEffort::High)
    );
    assert_eq!(metas[0].title.as_deref(), Some("custom session title"));
    assert_eq!(metas[0].workspace_root.as_deref(), Some("/work/medal"));
}

#[tokio::test]
async fn append_offloads_large_inline_media_to_blob_store_with_index_cache() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use medal_protocol::MediaSource;

    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();

    let root = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let raw_png = vec![0x89u8; DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES + 1024];
    let media_entry = SessionEntry::new(
        Some(root.id),
        200,
        EntryPayload::UserMessage {
            content: vec![
                ContentBlock::text("inspect screenshot"),
                ContentBlock::image_base64("image/png", BASE64.encode(&raw_png)),
            ],
        },
    );

    store.append(&sid, &root).await.unwrap();
    store.append(&sid, &media_entry).await.unwrap();

    let loaded = store.load_entries(&sid).await.unwrap();
    assert_eq!(loaded.len(), 2);
    let EntryPayload::UserMessage { content } = &loaded[1].payload else {
        panic!("expected user message");
    };
    let ContentBlock::Image { source, .. } = &content[1] else {
        panic!("expected image content block");
    };
    assert!(matches!(source, MediaSource::BlobRef { .. }));
    assert_eq!(store.blob_store().load_bytes(source).unwrap(), raw_png);

    // 增量索引缓存应零解析命中
    store.reset_parse_count();
    let metas = store.list_sessions().await.unwrap();
    assert_eq!(store.parse_count(), 0);
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].title.as_deref(), Some("inspect screenshot"));
    assert_eq!(metas[0].entry_count, 2);
}

#[tokio::test]
async fn write_lock_blocks_concurrent_writers_and_delete_while_allowing_reads() {
    let dir = tempdir().unwrap();
    let store_a = JsonlSessionStore::new(dir.path());
    let store_b = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();
    let root = SessionEntry::new(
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

    let lease = store_a.acquire_write_lock(&sid).await.unwrap();
    store_a.append_locked(&lease, &root).await.unwrap();

    // 另一实例无法获取写锁、无法绕过写锁追加、也无法删除，但可以只读加载与列举。
    assert!(matches!(
        store_b.acquire_write_lock(&sid).await,
        Err(StoreError::SessionBusy { session_id }) if session_id == sid
    ));
    let rename = SessionEntry::new(
        Some(root.id),
        200,
        EntryPayload::SessionRenamed {
            title: "outside".to_owned(),
        },
    );
    assert!(matches!(
        store_b.append(&sid, &rename).await,
        Err(StoreError::SessionBusy { session_id }) if session_id == sid
    ));
    assert!(matches!(
        store_b.delete_session(&sid).await,
        Err(StoreError::SessionBusy { session_id }) if session_id == sid
    ));

    let loaded = store_b.load_entries(&sid).await.unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(store_b.list_sessions().await.unwrap().len(), 1);

    // 释放写锁后，外部可正常加锁写入并删除（同时清理索引条目）。
    drop(lease);
    let lease_b = store_b.acquire_write_lock(&sid).await.unwrap();
    store_b.append_locked(&lease_b, &rename).await.unwrap();
    drop(lease_b);

    let after_rename = store_a.load_entries(&sid).await.unwrap();
    assert_eq!(after_rename.len(), 2);

    store_b.delete_session(&sid).await.unwrap();
    assert!(matches!(
        store_a.load_entries(&sid).await,
        Err(StoreError::SessionNotFound(id)) if id == sid
    ));
    assert_eq!(
        store_a.list_sessions().await.unwrap(),
        [] as [medal_protocol::SessionMeta; 0]
    );
}

#[tokio::test]
async fn child_append_refuses_to_recreate_deleted_session_file() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();
    let root = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    store.append(&sid, &root).await.unwrap();
    std::fs::remove_file(store.session_file_path(&sid)).unwrap();

    let orphan_child = SessionEntry::new(
        Some(root.id),
        200,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("after external rm")],
        },
    );
    let err = store.append(&sid, &orphan_child).await.unwrap_err();
    assert!(matches!(err, StoreError::SessionNotFound(id) if id == sid));
    assert!(!store.session_file_path(&sid).exists());
}

#[tokio::test]
async fn large_log_streams_long_records_and_repairs_only_the_tail() {
    let dir = tempdir().unwrap();
    let sid = SessionId::new();
    let store = JsonlSessionStore::new(dir.path());
    let path = store.session_file_path(&sid);
    let first = SessionEntry::new(
        None,
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("中".repeat(400_000))],
        },
    );
    let second = SessionEntry::new(
        Some(first.id),
        2,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("ok")],
        },
    );
    let mut raw = serde_json::to_vec(&first).unwrap();
    raw.extend_from_slice(b"\r\n\n{\"schema_version\":");
    fs::write(&path, &raw).await.unwrap();
    assert_eq!(
        store.load_entries(&sid).await.unwrap(),
        std::slice::from_ref(&first)
    );
    assert_eq!(fs::read(&path).await.unwrap(), raw);
    let strict = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
    assert!(matches!(
        strict.load_entries(&sid).await,
        Err(StoreError::CorruptedLog { line: 3, .. })
    ));
    store.append(&sid, &second).await.unwrap();
    assert_eq!(
        strict.load_entries(&sid).await.unwrap(),
        vec![first, second]
    );
}

fn list_root(timestamp: i64) -> SessionEntry {
    SessionEntry::new(
        None,
        timestamp,
        EntryPayload::SessionCreated {
            model: "test".into(),
            provider: None,
            system_prompt: String::new(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    )
}

#[tokio::test]
async fn recent_sessions_match_stable_full_sort_with_ties_and_limits() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    for timestamp in [2, 3, 1, 2, 7, 3, 2, 3, i64::MIN, i64::MAX] {
        store
            .append(&SessionId::new(), &list_root(timestamp))
            .await
            .unwrap();
    }
    let unsorted = store.scan_metas(None).await.unwrap();
    let mut sorted = unsorted.clone();
    crate::sort_sessions_desc(&mut sorted);
    for limit in 0..=sorted.len() + 1 {
        let mut actual = unsorted.clone();
        super::keep_recent(&mut actual, limit);
        assert_eq!(actual, sorted[..limit.min(sorted.len())]);
    }
    let (total, only) = store
        .recent_sessions(1, |m| m.updated_at_ms <= 7)
        .await
        .unwrap();
    assert_eq!(total, sorted.len());
    assert_eq!(only, [sorted[1].clone()]);
    let (total, empty) = store.recent_sessions(5, |_| false).await.unwrap();
    assert_eq!(total, sorted.len());
    assert_eq!(empty, []);
    assert_eq!(store.parse_count(), 0);
}

#[tokio::test]
async fn prefix_scan_skips_unrelated_logs_and_never_prunes_the_snapshot() {
    let dir = tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let a = "abcdaaaa-0000-7000-8000-000000000000".parse().unwrap();
    let b = "abcdbbbb-0000-7000-8000-000000000000".parse().unwrap();
    let other = "bbbbbbbb-0000-7000-8000-000000000000".parse().unwrap();
    store.append(&other, &list_root(1)).await.unwrap();
    let path = dir.path().join(INDEX_FILE_NAME);
    let before = fs::read(&path).await.unwrap();
    let mut bytes = serde_json::to_vec(&list_root(2)).unwrap();
    bytes.push(b'\n');
    fs::write(store.session_file_path(&a), &bytes)
        .await
        .unwrap();
    fs::write(store.session_file_path(&b), b"bad\nbad\n")
        .await
        .unwrap();
    store.reset_parse_count();
    assert_eq!(store.session_ids_by_prefix("FFFF").await.unwrap(), []);
    assert_eq!(store.parse_count(), 0);
    assert_eq!(store.session_ids_by_prefix("ABCDA").await.unwrap(), [a]);
    assert_eq!(store.parse_count(), 1);
    assert_eq!(store.session_ids_by_prefix("aBcD").await.unwrap(), [a]);
    assert_eq!(store.parse_count(), 3);
    assert_eq!(fs::read(&path).await.unwrap(), before);
    assert_eq!(store.list_sessions().await.unwrap().len(), 2);
    store.reset_parse_count();
    assert_eq!(store.session_ids_by_prefix("abcd").await.unwrap(), [a]);
    assert_eq!(store.parse_count(), 0);
    let mut padded = fs::read(&path).await.unwrap();
    padded.resize(1024 * 1024, b' ');
    fs::write(&path, &padded).await.unwrap();
    assert_eq!(store.session_ids_by_prefix("abcdaaaa-").await.unwrap(), [a]);
    assert_eq!(store.parse_count(), 1);
    assert_eq!(fs::read(&path).await.unwrap(), padded);
}

#[cfg(unix)]
#[tokio::test]
async fn retargeted_root_symlink_does_not_cause_lock_split_brain_or_enoent() {
    use std::os::unix::fs::symlink;

    let base = tempdir().unwrap();
    let target_a = base.path().join("target_a");
    let target_b = base.path().join("target_b");
    let link = base.path().join("sessions_link");
    std::fs::create_dir_all(&target_a).unwrap();
    std::fs::create_dir_all(&target_b).unwrap();
    symlink(&target_a, &link).unwrap();

    let old_store = JsonlSessionStore::new(&link);
    let sid = SessionId::new();
    let lease_a = old_store.acquire_write_lock(&sid).await.unwrap();
    old_store
        .append_locked(&lease_a, &list_root(1))
        .await
        .unwrap();
    drop(lease_a);

    // 将符号链接重定向到 target_b 并移除旧目录 target_a
    std::fs::remove_file(&link).unwrap();
    symlink(&target_b, &link).unwrap();
    std::fs::remove_dir_all(&target_a).unwrap();

    let new_store = JsonlSessionStore::new(&link);
    let lease_b = old_store.acquire_write_lock(&sid).await.unwrap();
    old_store
        .append_locked(&lease_b, &list_root(2))
        .await
        .unwrap();
    assert!(matches!(
        new_store.acquire_write_lock(&sid).await,
        Err(StoreError::SessionBusy { session_id }) if session_id == sid
    ));
    drop(lease_b);
    new_store.delete_session(&sid).await.unwrap();
}
