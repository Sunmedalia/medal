#![allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    AgentRuntime, CompactionRequest, CompactionResult, CompactionStrategy, ContextBudget,
    CoreError, DeterministicCompactor, HeuristicTokenEstimator, Hook, ModelProvider, ModelRequest,
    ModelStreamEvent, PolicyAction, PolicyConfig, PolicyEngine, PolicyRule, PostToolHookAction,
    ProjectionConfig, ProtectedPathPolicy, ProviderCapabilities, ProviderError, ReasoningEffort,
    RuntimeConfig, RuntimeDeps, SessionStore, ShellPrefixPolicy, StateError, StoreError,
    SubagentSpawner, SubagentSpec, ThinkingConfig, Tool, ToolContext, ToolError, ToolHookAction,
    ToolHookContext, ToolOutput, ToolRegistry, TruncationConfig,
};
use medal_protocol::{
    AgentEvent, ApprovalDecision, CapabilityKind, ConcurrencySafety, ContentBlock, EntryPayload,
    ErrorCode, PolicyMode, SessionEntry, SessionId, SessionMeta, StopReason, TokenUsage,
    ToolCallId, ToolOutputBlock, ToolSpec,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Barrier, Mutex, Notify};
use tokio_util::sync::CancellationToken;

use super::harness::*;

#[tokio::test]
async fn human_in_the_loop_approval_allow_deny_and_session_scope() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("a1", "mut_tool", json!({"step": 1}))])?,
        tool_call_events(vec![("a2", "mut_tool", json!({"step": 2}))])?,
        tool_call_events(vec![("a3", "mut_tool", json!({"step": 3}))])?,
        tool_call_events(vec![("a4", "mut_tool", json!({"step": 4}))])?,
        text_reply("finished"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            store,
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("modify files").await?;

    let mut approval_prompts = 0usize;
    let mut finished_errors = Vec::new();
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                approval_prompts += 1;
                let decision = match approval_prompts {
                    1 => ApprovalDecision::ApproveOnce,
                    2 => ApprovalDecision::Deny {
                        reason: Some("unsafe path".to_owned()),
                    },
                    _ => ApprovalDecision::ApproveForSession,
                };
                handle.approve_tool(call_id, decision).await?;
            }
            AgentEvent::ToolFinished { is_error, .. } => finished_errors.push(is_error),
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }

    assert_eq!(approval_prompts, 3);
    assert_eq!(finished_errors, vec![false, true, false, false]);

    let reqs = provider.recorded_requests().await;
    assert!(format!("{:?}", reqs[2].messages).contains("unsafe path"));

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 3：PolicyMode 分级 Bypass 与不可绕过的 HardDeny + 审计留痕
// =============================================================================

fn extract_tool_outcomes(events: &[AgentEvent]) -> Vec<(String, bool)> {
    extract_tool_finished(events)
        .into_iter()
        .map(|(name, is_error, _)| (name, is_error))
        .collect()
}

#[tokio::test]
async fn policy_modes_bypass_and_unbypassable_hard_deny() -> TestResult {
    let mut reg = ToolRegistry::new();
    for (name, cap) in [
        ("shell_exec", CapabilityKind::ProcessExec),
        ("soft_denied", CapabilityKind::Network),
        ("write_file", CapabilityKind::FsWrite),
    ] {
        reg.register(Arc::new(EchoNamedTool {
            name: name.to_owned(),
            capability: cap,
        }))?;
    }

    let mut cfg = PolicyConfig::safe_defaults();
    cfg.rules.push(PolicyRule {
        id: "deny-soft".to_owned(),
        tool_pattern: Some("soft_denied".to_owned()),
        capability: None,
        action: PolicyAction::Deny,
        hard_deny: false,
        reason: Some("soft policy deny".to_owned()),
    });
    let mut policy = PolicyEngine::new(cfg);
    policy.prepend_policy(Arc::new(ProtectedPathPolicy::default_write_protection()));
    policy.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("b1", "shell_exec", json!({"command": "echo hi"})),
            ("b2", "soft_denied", json!({})),
            ("b3", "write_file", json!({"path": ".env"})),
        ])?,
        text_reply("turn 1 done"),
        tool_call_events(vec![
            ("d1", "soft_denied", json!({})),
            ("d2", "write_file", json!({"path": ".env"})),
        ])?,
        text_reply("turn 2 done"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/workspace"),
        base_deps(
            provider,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            reg,
            policy,
        ),
    )
    .await?;

    handle.set_policy_mode(PolicyMode::BypassApprovals).await?;
    handle.prompt("phase 1").await?;
    let evts1 = drain_until_turn_done(&mut rx).await?;
    assert_eq!(
        extract_tool_outcomes(&evts1),
        vec![
            ("shell_exec".to_owned(), false),
            ("soft_denied".to_owned(), true),
            ("write_file".to_owned(), true),
        ]
    );
    assert!(
        !evts1
            .iter()
            .any(|e| matches!(e, AgentEvent::ApprovalRequested { .. }))
    );

    handle.set_policy_mode(PolicyMode::Yolo).await?;
    handle.prompt("phase 2").await?;
    let evts2 = drain_until_turn_done(&mut rx).await?;
    assert_eq!(
        extract_tool_outcomes(&evts2),
        vec![
            ("soft_denied".to_owned(), false),
            ("write_file".to_owned(), true)
        ]
    );

    let mode_changes: Vec<PolicyMode> = store
        .entries(&handle.session_id())
        .await
        .into_iter()
        .filter_map(|e| match e.payload {
            EntryPayload::PolicyModeChanged { current, .. } => Some(current),
            _ => None,
        })
        .collect();
    assert_eq!(
        mode_changes,
        vec![PolicyMode::BypassApprovals, PolicyMode::Yolo]
    );

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 4：Turn 中途取消（Cancel）与运行中插话纠偏（Steer）
// =============================================================================

#[tokio::test]
async fn resume_uses_current_model_and_policy_instead_of_historical_mode() -> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("write", "mut_tool", json!({}))])?,
        text_reply("finished"),
    ]));
    let deps = |registry| {
        base_deps(
            provider.clone(),
            store.clone(),
            registry,
            PolicyEngine::safe_defaults(),
        )
    };
    let (first, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("old", "sys", "/tmp"),
        deps(ToolRegistry::new()),
    )
    .await?;
    first.set_policy_mode(PolicyMode::AutoEdit).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionReady { .. }
    ));
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::PolicyModeChanged { .. }
    ));
    first.shutdown().await?;

    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutTool))?;
    let (handle, mut rx) = AgentRuntime::resume(
        first.session_id(),
        RuntimeConfig::new("new", "sys", "/tmp"),
        deps(reg),
    )
    .await?;
    handle.prompt("write").await?;
    let mut asked = false;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                asked = true;
                handle
                    .approve_tool(call_id, ApprovalDecision::Deny { reason: None })
                    .await?;
            }
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(asked);
    let requests = provider.recorded_requests().await;
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|req| req.model == "new"));
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_mode_change_preserves_approval_and_failed_turn_remains_recoverable() -> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("write", "mut_tool", json!({}))])?,
        text_reply("finished"),
    ]));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutTool))?;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(provider, store.clone(), reg, PolicyEngine::safe_defaults()),
    )
    .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionReady { .. }
    ));
    store.fail_next_append.store(true, Ordering::SeqCst);
    handle.set_policy_mode(PolicyMode::AutoEdit).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::Error {
            code: medal_protocol::ErrorCode::Store,
            ..
        }
    ));
    assert_eq!(store.entries(&handle.session_id()).await.len(), 1);

    store.fail_next_append.store(true, Ordering::SeqCst);
    handle.prompt("failed append").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::Failed,
            ..
        })
    ));

    handle.prompt("verify standard mode").await?;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                handle
                    .approve_tool(call_id, ApprovalDecision::Deny { reason: None })
                    .await?;
                break;
            }
            AgentEvent::ToolStarted { .. } | AgentEvent::TurnCompleted { .. } => {
                return Err("unpersisted mode took effect".into());
            }
            _ => {}
        }
    }
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 8：审批后致命工具错误仍留痕、超时级联取消、PauseTurn / MaxSteps、多思考块与平滑压缩
// =============================================================================

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn runtime_controls_model_switch_thinking_rename_plan_and_snapshot() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "read_probe".to_owned(),
        capability: CapabilityKind::FsRead,
    }))?;
    reg.register(Arc::new(EchoNamedTool {
        name: "write_probe".to_owned(),
        capability: CapabilityKind::FsWrite,
    }))?;

    let initial_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("c1", "write_probe", json!({})),
            ("c2", "read_probe", json!({})),
        ])?,
        text_reply("plan step finished"),
    ]));
    let next_provider = Arc::new(ScriptedProvider::new(vec![text_reply(
        "switched model reply",
    )]));
    let store = Arc::new(InMemoryStore::default());

    let deps = base_deps(
        initial_provider.clone(),
        store.clone(),
        reg,
        PolicyEngine::safe_defaults(),
    );
    let (handle, mut rx) =
        AgentRuntime::spawn_new(RuntimeConfig::new("claude-sonnet-5-6", "sys", "/ws"), deps)
            .await?;

    let _ready = next_event(&mut rx).await?;

    // 1. 切入 Plan 模式并重命名会话、更新思考强度
    handle.set_policy_mode(PolicyMode::Plan).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::PolicyModeChanged {
            current: PolicyMode::Plan,
            ..
        }
    ));

    handle.rename_session("design cli architecture").await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionRenamed { ref title } if title == "design cli architecture"
    ));

    handle
        .set_thinking(ThinkingConfig::adaptive(ReasoningEffort::XHigh))
        .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::ThinkingChanged { .. }
    ));

    // 2. Plan 模式下写操作应被拦截（不弹 Approve），读操作自动放行
    handle.prompt("inspect and try write").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    let finished = extract_tool_finished(&events);
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0].0, "write_probe");
    assert!(finished[0].1);
    assert_eq!(finished[1].0, "read_probe");
    assert!(!finished[1].1);

    // 3. 热切换模型并校验新 Provider 收到请求且携带最新 ThinkingConfig
    handle
        .switch_model(medal_core::ModelSwitchSpec {
            model_id: "gpt-6.3-astra".to_owned(),
            provider_id: Some("openai".to_owned()),
            provider: next_provider.clone(),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget {
                context_window: 1_050_000,
                reserve_output_tokens: 32_000,
                compaction_threshold_percent: 80,
                max_compaction_trigger_tokens: Some(240_000),
            },
            max_tokens: 16_384,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            cache_ttl: medal_protocol::CacheTtl::Extended,
            registry: None,
        })
        .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::ModelChanged {
            ref previous,
            ref current
        } if previous == "claude-sonnet-5-6" && current == "gpt-6.3-astra"
    ));

    handle.prompt("after switch").await?;
    let _ = drain_until_turn_done(&mut rx).await?;

    let switched_reqs = next_provider.recorded_requests().await;
    assert_eq!(switched_reqs.len(), 1);
    assert_eq!(switched_reqs[0].model, "gpt-6.3-astra");
    assert_eq!(
        switched_reqs[0].thinking.effort,
        Some(ReasoningEffort::High)
    );

    // 4. 快照查询应准确反映当前模型、标题、模式、上下文拆解与 2 个可回退轮次
    let snap = handle.snapshot().await?;
    assert_eq!(snap.model, "gpt-6.3-astra");
    assert_eq!(snap.title.as_deref(), Some("design cli architecture"));
    assert_eq!(snap.workspace_root.as_deref(), Some("/ws"));
    assert_eq!(snap.policy_mode, PolicyMode::Plan);
    assert_eq!(snap.rewind_points.len(), 2);
    assert_eq!(
        snap.context.system_prompt_tokens
            + snap.context.tools_tokens
            + snap.context.compaction_summary_tokens
            + snap.context.messages_tokens,
        snap.context.total_estimated_tokens
    );

    // 4.5 active_branch 应精确返回从 SessionCreated 到当前 HEAD 的正序节点，并在 fork 后隔离旧分支
    let branch_before_fork = handle.active_branch().await?;
    assert!(branch_before_fork.len() >= 4);
    assert!(matches!(
        branch_before_fork.first().map(|e| &e.payload),
        Some(EntryPayload::SessionCreated { .. })
    ));
    let target_fork_id = snap.rewind_points[0]
        .parent_entry_id
        .ok_or("missing fork target")?;
    handle.fork(target_fork_id).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionForked { .. }
    ));
    let branch_after_fork = handle.active_branch().await?;
    assert!(branch_after_fork.len() < branch_before_fork.len());
    assert_eq!(branch_after_fork.last().map(|e| e.id), Some(target_fork_id));

    // 5. ClearSessionApprovals 事件确认
    handle.clear_session_approvals().await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionApprovalsCleared { cleared_count: 0 }
    ));

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn resume_restores_saved_thinking_including_disabled_and_fork_reverts_initial_metadata()
-> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let initial_thinking = ThinkingConfig::adaptive(ReasoningEffort::Medium);

    let mut cfg = RuntimeConfig::new("claude-sonnet-5-6", "sys", "/ws").with_provider("anthropic");
    cfg.projection.thinking = initial_thinking.clone();

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::new(ScriptedProvider::new(vec![text_reply("t1")])),
            Arc::clone(&store) as Arc<dyn SessionStore>,
            ToolRegistry::new(),
            PolicyEngine::safe_defaults().with_mode(PolicyMode::AutoEdit),
        ),
    )
    .await?;
    let sid = handle.session_id();
    let _ = next_event(&mut rx).await?;

    // 验证 SessionCreated 持久化了初始 provider / thinking / policy_mode
    let entries = store.entries(&sid).await;
    let root_id = entries[0].id;
    assert!(matches!(
        &entries[0].payload,
        EntryPayload::SessionCreated {
            provider: Some(p),
            thinking: Some(t),
            policy_mode: Some(PolicyMode::AutoEdit),
            ..
        } if p == "anthropic" && *t == initial_thinking
    ));

    // 运行中显式关闭思考、切换模型/Provider 并切到 Plan 模式
    handle.set_thinking(ThinkingConfig::disabled()).await?;
    let _ = next_event(&mut rx).await?;
    handle.set_policy_mode(PolicyMode::Plan).await?;
    let _ = next_event(&mut rx).await?;
    handle
        .switch_model(medal_core::ModelSwitchSpec {
            model_id: "gpt-6.3-astra".to_owned(),
            provider_id: Some("openai".to_owned()),
            provider: Arc::new(ScriptedProvider::new(vec![text_reply("switched")])),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 8_192,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: medal_protocol::CacheTtl::Standard,
            registry: None,
        })
        .await?;
    let _ = next_event(&mut rx).await?;
    handle.shutdown().await?;

    // 恢复会话：即使调用方默认配置启用了 High 思考，use_saved_thinking = true 也必须恢复活跃分支保存的 disabled！
    let resume_provider = Arc::new(ScriptedProvider::new(vec![text_reply("resumed")]));
    let mut resume_cfg = RuntimeConfig::new("gpt-6.3-astra", "sys", "/ws");
    resume_cfg.projection.thinking = ThinkingConfig::adaptive(ReasoningEffort::High);
    resume_cfg.use_saved_thinking = true;

    let (resumed, mut rx2) = AgentRuntime::resume(
        sid,
        resume_cfg,
        base_deps(
            Arc::clone(&resume_provider) as Arc<dyn ModelProvider>,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            ToolRegistry::new(),
            PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan),
        ),
    )
    .await?;
    let _ = next_event(&mut rx2).await?;

    let snap_resumed = resumed.snapshot().await?;
    assert_eq!(snap_resumed.provider.as_deref(), Some("openai"));
    assert!(!snap_resumed.thinking.is_enabled());

    // Fork 回 root 节点：必须还原 SessionCreated 时的初始 model / provider / thinking / policy_mode
    resumed.fork(root_id).await?;
    assert!(matches!(
        next_event(&mut rx2).await?,
        AgentEvent::SessionForked { .. }
    ));
    let snap_forked = resumed.snapshot().await?;
    assert_eq!(snap_forked.model, "claude-sonnet-5-6");
    assert_eq!(snap_forked.provider.as_deref(), Some("anthropic"));
    assert_eq!(snap_forked.thinking, initial_thinking);
    assert_eq!(snap_forked.policy_mode, PolicyMode::AutoEdit);

    resumed.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_audit_compensates_host_writes_and_retry_replays_once() -> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            provider,
            store.clone(),
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionReady { .. }
    ));
    let before = handle.snapshot().await?;
    let (tx, mut log) = tokio::sync::mpsc::unbounded_channel();
    let record = |start, end| {
        let tx = tx.clone();
        medal_core::RuntimeWrite::new(move || {
            tx.send(start).unwrap();
            Ok(move || {
                tx.send(end).unwrap();
                Ok(())
            })
        })
    };
    store.fail_next_append.store(true, Ordering::SeqCst);
    let change = medal_core::LiveSetting::PolicyMode(PolicyMode::Plan);
    let write = record("config", "undo config").then(record("auth", "undo auth"));
    assert!(
        handle
            .apply_setting_with_write(change, Some(write))
            .await
            .is_err()
    );
    for expected in ["config", "auth", "undo auth", "undo config"] {
        assert_eq!(log.try_recv()?, expected);
    }
    let after = handle.snapshot().await?;
    assert_eq!(before.head_entry_id, after.head_entry_id);
    assert_eq!(before.policy_mode, after.policy_mode);
    assert_eq!(store.entries(&handle.session_id()).await.len(), 1);
    handle
        .apply_setting_with_write(
            medal_core::LiveSetting::PolicyMode(PolicyMode::Plan),
            Some(record("retry", "undo retry")),
        )
        .await?;
    assert_eq!(log.try_recv()?, "retry");
    assert!(log.is_empty() && rx.is_empty());
    let entries = store.entries(&handle.session_id()).await;
    assert_eq!(entries.len(), 2);
    let replay = medal_core::SessionState::from_entries(handle.session_id(), entries)?;
    assert_eq!(replay.policy_mode(), Some(PolicyMode::Plan));
    handle.shutdown().await?;
    Ok(())
}
