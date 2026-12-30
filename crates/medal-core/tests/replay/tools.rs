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
async fn parallel_reads_and_serial_write_barrier() -> TestResult {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(BarrierReadTool {
        log: Arc::clone(&log),
        batch1: Arc::new(Barrier::new(2)),
        batch2: Arc::new(Barrier::new(2)),
    }))?;
    reg.register(Arc::new(WriteBarrierTool {
        log: Arc::clone(&log),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("c1", "read_probe", json!({"label": "a", "batch": 1})),
            ("c2", "read_probe", json!({"label": "b", "batch": 1})),
            ("c3", "write_probe", json!({})),
            ("c4", "read_probe", json!({"label": "d", "batch": 2})),
            ("c5", "read_probe", json!({"label": "e", "batch": 2})),
        ])?,
        text_reply("all done"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::new(PolicyConfig::allow_all());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(provider, store, reg, policy),
    )
    .await?;

    handle.prompt("run batch").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        }
    )));

    let trace = log.lock().await.clone();
    let pos = |needle: &str| -> TestResult<usize> {
        trace
            .iter()
            .position(|x| x == needle)
            .ok_or_else(|| format!("missing trace '{needle}'").into())
    };
    let mut_pos = pos("mutating_c")?;
    assert!(pos("end:a")? < mut_pos && pos("end:b")? < mut_pos);
    assert!(mut_pos < pos("start:d")? && mut_pos < pos("start:e")?);

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 2：人工审批（ApproveOnce / Deny 自纠错 / ApproveForSession）无死锁
// =============================================================================

#[tokio::test]
async fn hooks_modify_block_redact_and_output_truncation() -> TestResult {
    let spill_dir = tempdir()?;
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(VerboseTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("h1", "verbose_tool", json!({"mode": "block"})),
            ("h2", "verbose_tool", json!({"mode": "rewrite"})),
        ])?,
        text_reply("hook check complete"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.truncation = TruncationConfig {
        max_inline_bytes: 220,
        spill_dir: Some(spill_dir.path().to_path_buf()),
    };
    let observed_after_inputs = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(
        provider,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        reg,
        PolicyEngine::safe_defaults(),
    );
    deps.hooks.push(Arc::new(GuardHook {
        observed_after_inputs: Arc::clone(&observed_after_inputs),
    }));

    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    handle.prompt("test hooks").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let finished = extract_tool_finished(&events);
    assert_eq!(finished.len(), 2);
    assert!(finished[0].1);
    assert!(finished[0].2.contains("blocked by guard"));

    assert!(!finished[1].1);
    assert!(finished[1].2.contains("mode=rewritten"));
    assert!(!finished[1].2.contains("SECRET_TOKEN_123"));
    assert!(finished[1].2.contains("[REDACTED]"));
    assert_eq!(
        observed_after_inputs.lock().await.as_slice(),
        &[json!({"mode": "rewritten"})]
    );

    let entries = store.entries(&handle.session_id()).await;
    let tool_results_json = entries
        .iter()
        .find_map(|e| match &e.payload {
            EntryPayload::ToolResults { results, .. } => Some(format!("{results:?}")),
            _ => None,
        })
        .ok_or("missing ToolResults entry")?;
    assert!(tool_results_json.contains("TruncatedNotice"));
    assert!(tool_results_json.contains("h2.txt"));
    assert!(!tool_results_json.contains("SECRET_TOKEN_123"));

    // 验证先脱敏后落盘：磁盘 spill 文件内不得残留未脱敏密钥
    let spilled_disk = tokio::fs::read_to_string(spill_dir.path().join("h2.txt")).await?;
    assert!(spilled_disk.contains("[REDACTED]"));
    assert!(!spilled_disk.contains("SECRET_TOKEN_123"));

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 7：子代理权限收紧、工具白名单裁剪与父级级联取消
// =============================================================================

struct FatalAfterApprovalTool;

#[async_trait]
impl Tool for FatalAfterApprovalTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fatal_mut".to_owned(),
            description: "fails internally".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Internal {
            message: "disk hardware fault".to_owned(),
        })
    }
}

#[tokio::test]
async fn approval_record_and_tool_finished_preserved_on_fatal_tool_error() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(FatalAfterApprovalTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![tool_call_events(vec![(
        "f1",
        "fatal_mut",
        json!({}),
    )])?]));
    let store = Arc::new(InMemoryStore::default());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            provider.clone(),
            Arc::clone(&store) as Arc<dyn SessionStore>,
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("run fatal").await?;
    let mut saw_started = false;
    let mut saw_finished_err = false;
    let final_stop = loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                handle
                    .approve_tool(call_id, ApprovalDecision::ApproveOnce)
                    .await?;
            }
            AgentEvent::ToolStarted { .. } => saw_started = true,
            AgentEvent::ToolFinished {
                is_error,
                output_preview,
                ..
            } => {
                assert!(!output_preview.contains("disk hardware fault"));
                saw_finished_err = is_error;
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => break stop_reason,
            _ => {}
        }
    };

    assert!(saw_started);
    assert!(saw_finished_err);
    // ToolError::Internal 隔离为该 call_id 的错误 ToolResult，回合可继续收口而非直接中止
    assert_eq!(final_stop, StopReason::EndTurn);

    let entries = store.entries(&handle.session_id()).await;
    assert!(entries.iter().any(|e| matches!(
        &e.payload,
        EntryPayload::ApprovalRecorded { tool_name, decision: ApprovalDecision::ApproveOnce, .. }
            if tool_name == "fatal_mut"
    )));
    assert!(entries.iter().any(|e| matches!(
        &e.payload,
        EntryPayload::ToolResults { results, .. } if !results.is_empty()
    )));

    let reqs = provider.recorded_requests().await;
    let follow_up = format!("{:?}", reqs[1].messages);
    assert!(!follow_up.contains("disk hardware fault"));
    assert!(follow_up.contains("Verify side effects"));
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn tool_timeout_cancels_child_token_cleanly() -> TestResult {
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(BlockingTool {
        was_cancelled: Arc::clone(&saw_cancel),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("t1", "blocking_tool", json!({}))])?,
        text_reply("recovered after timeout"),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.default_tool_timeout = Duration::from_millis(40);

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::new(PolicyConfig::allow_all()),
        ),
    )
    .await?;

    handle.prompt("timeout test").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert!(saw_cancel.load(Ordering::SeqCst));
    let finished = extract_tool_finished(&events);
    assert_eq!(finished.len(), 1);
    assert!(finished[0].1);
    assert!(finished[0].2.contains("timed out"));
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

#[tokio::test]
async fn todo_updates_persist_to_dag_and_rewind_across_fork() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MockTodoTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![(
            "t1",
            "todo_write",
            json!({"items": [{"id": "1", "content": "Phase A", "status": "in_progress"}]}),
        )])?,
        text_reply("turn 1 done"),
        tool_call_events(vec![(
            "t2",
            "todo_write",
            json!({"items": [
                {"id": "1", "content": "Phase A", "status": "completed"},
                {"id": "2", "content": "Phase B", "status": "pending"}
            ]}),
        )])?,
        text_reply("turn 2 done"),
    ]));

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.max_todo_closure_nudges = 0;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    let _ = next_event(&mut rx).await?;

    handle.prompt("start").await?;
    let evts1 = drain_until_turn_done(&mut rx).await?;
    assert!(evts1.iter().any(|e| matches!(
        e,
        AgentEvent::TodoListUpdated { items } if items.len() == 1 && items[0].id == "1"
    )));
    let snap1 = handle.snapshot().await?;
    assert_eq!(snap1.todos.len(), 1);
    let turn1_head = snap1.head_entry_id.ok_or("missing head after turn 1")?;

    handle.prompt("continue").await?;
    let _ = drain_until_turn_done(&mut rx).await?;
    assert_eq!(handle.snapshot().await?.todos.len(), 2);

    handle.fork(turn1_head).await?;
    let _ = next_event(&mut rx).await?;
    let snap_rewound = handle.snapshot().await?;
    assert_eq!(snap_rewound.todos.len(), 1);
    assert_eq!(
        snap_rewound.todos[0].status,
        medal_protocol::TodoStatus::InProgress
    );

    handle.shutdown().await?;
    Ok(())
}

struct MockAskUserTool;

#[async_trait]
impl Tool for MockAskUserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".to_owned(),
            description: "ask user".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Pure,
        }
    }

    async fn execute(&self, ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let Some(handle) = ctx.user_question else {
            return Ok(ToolOutput::error("ask_user unavailable in headless mode"));
        };
        let question = input["question"].as_str().unwrap_or("?").to_owned();
        let resp = handle
            .ask(
                medal_protocol::UserQuestionRequest {
                    question,
                    options: vec![medal_protocol::UserQuestionOption {
                        label: "Option A".to_owned(),
                        description: None,
                    }],
                    multi_select: false,
                    allow_freeform: true,
                },
                &ctx.cancel,
            )
            .await?;
        Ok(ToolOutput::text(format!(
            "selected={:?} freeform={:?}",
            resp.selected_options, resp.freeform_text
        )))
    }
}

#[tokio::test]
async fn ask_user_suspends_receives_reply_and_guards_headless_mode() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MockAskUserTool))?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("q1", "ask_user", json!({"question": "Pick one"}))])?,
        text_reply("used Option A"),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.allow_user_questions = true;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    let _ = next_event(&mut rx).await?;

    handle.prompt("help me decide").await?;
    let mut got_answer = false;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::UserQuestionRequested {
                call_id, request, ..
            } => {
                assert_eq!(request.question, "Pick one");
                handle
                    .answer_user_question(
                        call_id,
                        medal_protocol::UserQuestionResponse {
                            selected_options: vec!["Option A".to_owned()],
                            freeform_text: Some("fast path".to_owned()),
                            cancelled: false,
                        },
                    )
                    .await?;
            }
            AgentEvent::ToolFinished {
                tool_name,
                is_error,
                output_preview,
                ..
            } if tool_name == "ask_user" => {
                assert!(!is_error && output_preview.contains("Option A"));
                got_answer = true;
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, StopReason::EndTurn);
                break;
            }
            _ => {}
        }
    }
    assert!(got_answer);
    handle.shutdown().await?;

    let mut headless_reg = ToolRegistry::new();
    headless_reg.register(Arc::new(MockAskUserTool))?;
    let headless_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("q2", "ask_user", json!({"question": "Blocked?"}))])?,
        text_reply("proceeded with default"),
    ]));
    let (h2, mut rx2) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            headless_provider,
            Arc::new(InMemoryStore::default()),
            headless_reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h2.prompt("run headless").await?;
    let evts2 = drain_until_turn_done(&mut rx2).await?;
    assert!(
        evts2
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolFinished { is_error: true, output_preview, .. } if output_preview.contains("headless")))
    );
    h2.shutdown().await?;
    Ok(())
}

struct MockTodoTool;

#[async_trait]
impl Tool for MockTodoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_write".to_owned(),
            description: "update todo list".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Pure,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let items: Vec<medal_protocol::TodoItem> = serde_json::from_value(input["items"].clone())
            .map_err(|e| ToolError::InvalidInput {
            message: e.to_string(),
        })?;
        Ok(ToolOutput::text(format!("updated {} todos", items.len())).with_todo_update(items))
    }
}

#[tokio::test]
async fn bounded_todo_closure_nudge_prompts_model_until_completed_or_capped() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MockTodoTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        // 1. 写入一条 Pending todo
        tool_call_events(vec![(
            "t1",
            "todo_write",
            json!({"items": [{"id": "1", "content": "Verify tests", "status": "in_progress"}]}),
        )])?,
        // 2. 模型试图过早结束，但仍有未完成 todo -> 触发第 1 次收口提醒
        text_reply("I think I am done"),
        // 3. 收到提醒后标记 completed
        tool_call_events(vec![(
            "t2",
            "todo_write",
            json!({"items": [{"id": "1", "content": "Verify tests", "status": "completed"}]}),
        )])?,
        // 4. 全部完成后正常收口
        text_reply("All todos verified and completed."),
    ]));

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("finish everything").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 4);
    let nudge_dump = format!("{:?}", reqs[2].messages);
    assert!(nudge_dump.contains("unfinished items in your todo list"));
    assert!(nudge_dump.contains("Verify tests"));

    let snap = handle.snapshot().await?;
    assert_eq!(snap.todos[0].status, medal_protocol::TodoStatus::Completed);
    handle.shutdown().await?;
    Ok(())
}
