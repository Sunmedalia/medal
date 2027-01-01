use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, ApprovalDecision, ContentBlock, ErrorCode, SessionId, ToolCall, ToolCallId,
    ToolOutputBlock, ToolSpec, TurnId,
};
use serde_json::{Value, json};
use tokio::sync::{RwLock, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, ToolError};
use crate::policy::PolicyEngine;
use crate::ports::{
    ExecutionSandbox, Hook, Tool, ToolContext, ToolHookAction, ToolHookContext, ToolOutput,
    UserQuestionBroker,
};
use crate::tool::ToolRegistry;
use crate::truncation::TruncationConfig;

use super::budget::{
    MAX_TOOL_INPUT_TOTAL_BYTES, summarize_tool_input, summarize_tool_input_bounded,
};
use super::{ApprovalBroker, MalformedInputMap, ToolCallOutcome, ToolPipeline};

#[test]
fn serialized_budget_includes_escaped_keys_values_and_markers() {
    let escaped = "\x00\x08\x0c\n\t\r\\\"汉";
    let text = escaped.repeat(3000);
    let small = json!({"str": escaped, "nested": [1, false, null]});
    assert_eq!(summarize_tool_input(&small), small);
    for input in [
        json!([text, text, text]),
        json!({(text.clone()): true}),
        json!({"a": [text, text], "b": text}),
    ] {
        let (summary, size) =
            summarize_tool_input_bounded(&input, MAX_TOOL_INPUT_TOTAL_BYTES).unwrap();
        assert_eq!(serde_json::to_vec(&summary).unwrap().len(), size);
        assert!(size <= MAX_TOOL_INPUT_TOTAL_BYTES);
    }

    // 输入自带 `_truncated` 键时不得覆盖原值，且精确字节统计仍需一致
    let collision = json!({
        "_truncated": "keep",
        "a": text,
        "b": text,
        "c": text,
        "d": text,
    });
    let (summary, size) =
        summarize_tool_input_bounded(&collision, MAX_TOOL_INPUT_TOTAL_BYTES).unwrap();
    assert_eq!(summary["_truncated"], "keep");
    assert!(summary.get("_truncated_1").is_some());
    assert_eq!(serde_json::to_vec(&summary).unwrap().len(), size);
    assert!(size <= MAX_TOOL_INPUT_TOTAL_BYTES);
}

#[test]
fn summarize_tool_input_bounds_total_payload_across_large_arrays_and_objects() {
    let big_items: Vec<Value> = (0..500)
        .map(|i| Value::String(format!("entry-{i:04}-{}", "x".repeat(500))))
        .collect();
    let input = json!({ "items": big_items, "extra": "ignored-when-exhausted" });
    let summarized = summarize_tool_input(&input);
    let serialized = serde_json::to_string(&summarized).unwrap();
    assert!(
        serialized.len() <= MAX_TOOL_INPUT_TOTAL_BYTES,
        "serialized size unexpectedly large: {}",
        serialized.len()
    );
    assert!(serialized.contains("more items") || serialized.contains("_truncated"));
}

struct StubPipelineSandbox;

#[async_trait::async_trait]
impl ExecutionSandbox for StubPipelineSandbox {
    fn validate_path(
        &self,
        path: &std::path::Path,
        _access: crate::ports::PathAccess,
    ) -> Result<PathBuf, crate::error::SandboxError> {
        Ok(path.to_path_buf())
    }

    async fn exec(
        &self,
        _spec: crate::ports::CommandSpec,
        _cancel: CancellationToken,
    ) -> Result<crate::ports::CommandOutput, crate::error::SandboxError> {
        Ok(crate::ports::CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        })
    }
}

struct LeakingProgressTool;

#[async_trait::async_trait]
impl Tool for LeakingProgressTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "leak_prog".to_owned(),
            description: "leaks ProgressSender into background task".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        let leaked = ctx.progress.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            leaked.emit("too late");
        });
        ctx.progress.emit("starting");
        Ok(ToolOutput::text("done"))
    }
}

struct AskReadTool;

#[async_trait::async_trait]
impl Tool for AskReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_read".to_owned(),
            description: "read-only tool that requires approval".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let tag = input["tag"].as_str().unwrap_or("ok");
        Ok(ToolOutput::text(format!("read:{tag}")))
    }
}

struct BlockingHook;

#[async_trait::async_trait]
impl Hook for BlockingHook {
    fn name(&self) -> &'static str {
        "blocking-hook"
    }

    async fn before_tool(&self, ctx: &ToolHookContext) -> Result<ToolHookAction, CoreError> {
        if ctx.input.get("block").and_then(Value::as_bool) == Some(true) {
            Ok(ToolHookAction::Block {
                reason: "blocked by hook".to_owned(),
            })
        } else {
            Ok(ToolHookAction::Continue)
        }
    }
}

fn make_test_pipeline(
    registry: ToolRegistry,
    policy: PolicyEngine,
    hooks: Vec<Arc<dyn Hook>>,
) -> (ToolPipeline, mpsc::Receiver<AgentEvent>) {
    let (event_tx, event_rx) = mpsc::channel(64);
    let (rev_tx, _rev_rx) = watch::channel(0_u64);
    let pipeline = ToolPipeline {
        user_intent: String::new(),
        recent_tools: Vec::new(),
        session_id: SessionId::new(),
        workspace_root: PathBuf::from("/tmp"),
        is_subagent: false,
        allow_user_questions: false,
        sandbox_enabled: true,
        read_only_locked: false,
        default_tool_timeout: Duration::from_secs(5),
        truncation: TruncationConfig::default(),
        max_batch_inline_bytes: 96 * 1024,
        registry: Arc::new(registry),
        sandbox: Arc::new(StubPipelineSandbox),
        policy: Arc::new(RwLock::new(policy)),
        policy_revision: Arc::new(rev_tx),
        hooks: Arc::new(hooks),
        approvals: ApprovalBroker::new(),
        questions: UserQuestionBroker::new(),
        event_tx,
    };
    (pipeline, event_rx)
}

#[tokio::test]
async fn leaked_progress_sender_does_not_hang_pipeline() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(LeakingProgressTool)).unwrap();
    let (pipeline, _rx) = make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());

    let call = ToolCall {
        id: ToolCallId::new("c_leak").unwrap(),
        name: "leak_prog".to_owned(),
        input: json!({}),
    };
    let (outcomes, err) = tokio::time::timeout(
        Duration::from_secs(2),
        pipeline.execute_batches(
            TurnId::new(),
            vec![call],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("pipeline must not hang when tool leaks ProgressSender");

    assert!(err.is_none());
    assert_eq!(outcomes.len(), 1);
}

#[tokio::test]
async fn closed_event_channel_cancels_approval_instead_of_hanging() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(AskReadTool)).unwrap();
    let mut policy = PolicyEngine::safe_defaults();
    policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
        crate::policy::PolicyRule {
            id: "ask-all-read".to_owned(),
            tool_pattern: Some("ask_read".to_owned()),
            capability: None,
            action: crate::policy::PolicyAction::Ask,
            hard_deny: false,
            reason: Some("confirm".to_owned()),
        },
    ])));

    let (pipeline, event_rx) = make_test_pipeline(reg, policy, Vec::new());
    drop(event_rx);

    let call = ToolCall {
        id: ToolCallId::new("c_closed").unwrap(),
        name: "ask_read".to_owned(),
        input: json!({}),
    };
    let (_outcomes, err) = tokio::time::timeout(
        Duration::from_secs(2),
        pipeline.execute_batches(
            TurnId::new(),
            vec![call],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("approval wait must not hang when event_rx is dropped");
    assert!(matches!(err, Some(CoreError::Cancelled)));
}

#[tokio::test]
async fn tool_started_and_finished_are_paired_across_all_early_error_paths() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(AskReadTool)).unwrap();
    let mut policy = PolicyEngine::safe_defaults();
    policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
        crate::policy::PolicyRule {
            id: "deny-ask-read".to_owned(),
            tool_pattern: Some("ask_read".to_owned()),
            capability: None,
            action: crate::policy::PolicyAction::Deny,
            hard_deny: false,
            reason: Some("denied".to_owned()),
        },
    ])));
    let (pipeline, mut event_rx) = make_test_pipeline(reg, policy, vec![Arc::new(BlockingHook)]);

    let id_bad_json = ToolCallId::new("c1").unwrap();
    let id_unknown = ToolCallId::new("c2").unwrap();
    let id_hook = ToolCallId::new("c3").unwrap();
    let id_policy = ToolCallId::new("c4").unwrap();
    let mut malformed = MalformedInputMap::new();
    malformed.insert(id_bad_json.clone(), "expected EOF".to_owned());

    let calls = vec![
        ToolCall {
            id: id_bad_json.clone(),
            name: "ask_read".to_owned(),
            input: Value::String("{bad".to_owned()),
        },
        ToolCall {
            id: id_unknown.clone(),
            name: "no_such_tool".to_owned(),
            input: json!({}),
        },
        ToolCall {
            id: id_hook.clone(),
            name: "ask_read".to_owned(),
            input: json!({"block": true}),
        },
        ToolCall {
            id: id_policy.clone(),
            name: "ask_read".to_owned(),
            input: json!({}),
        },
    ];

    let (outcomes, err) = pipeline
        .execute_batches(TurnId::new(), calls, &malformed, CancellationToken::new())
        .await;
    assert!(err.is_none());
    assert_eq!(outcomes.len(), 4);
    drop(pipeline);

    let mut started = Vec::new();
    let mut finished = Vec::new();
    while let Some(evt) = event_rx.recv().await {
        match evt {
            AgentEvent::ToolStarted { call_id, .. } => started.push(call_id),
            AgentEvent::ToolFinished { call_id, .. } => finished.push(call_id),
            _ => {}
        }
    }
    assert_eq!(started.len(), 4);
    assert_eq!(finished.len(), 4);
    for id in [id_bad_json, id_unknown, id_hook, id_policy] {
        assert!(started.contains(&id), "missing ToolStarted for {id}");
        assert!(finished.contains(&id), "missing ToolFinished for {id}");
    }
}

#[tokio::test]
async fn parallel_batch_approve_for_session_unblocks_sibling_waiting_asks() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(AskReadTool)).unwrap();
    let mut policy = PolicyEngine::safe_defaults();
    policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
        crate::policy::PolicyRule {
            id: "ask-all-read".to_owned(),
            tool_pattern: Some("ask_read".to_owned()),
            capability: None,
            action: crate::policy::PolicyAction::Ask,
            hard_deny: false,
            reason: Some("confirm".to_owned()),
        },
    ])));

    let (pipeline, mut event_rx) = make_test_pipeline(reg, policy, Vec::new());
    let approvals = pipeline.approvals.clone();

    let calls = vec![
        ToolCall {
            id: ToolCallId::new("p1").unwrap(),
            name: "ask_read".to_owned(),
            input: json!({"tag": "a"}),
        },
        ToolCall {
            id: ToolCallId::new("p2").unwrap(),
            name: "ask_read".to_owned(),
            input: json!({"tag": "b"}),
        },
        ToolCall {
            id: ToolCallId::new("p3").unwrap(),
            name: "ask_read".to_owned(),
            input: json!({"tag": "c"}),
        },
    ];

    let exec_task = tokio::spawn(async move {
        pipeline
            .execute_batches(
                TurnId::new(),
                calls,
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await
    });

    // 等待全部 3 个并行调用都挂起在 ApprovalRequested，然后只答复第 1 个 ApproveForSession
    let mut first_id = None;
    let mut ask_count = 0usize;
    while ask_count < 3 {
        let evt = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let AgentEvent::ApprovalRequested { call_id, .. } = evt {
            if first_id.is_none() {
                first_id = Some(call_id);
            }
            ask_count += 1;
        }
    }
    assert!(
        approvals
            .resolve(&first_id.unwrap(), ApprovalDecision::ApproveForSession)
            .await
    );

    let (outcomes, err) = tokio::time::timeout(Duration::from_secs(2), exec_task)
        .await
        .expect("sibling asks must unblock after ApproveForSession")
        .unwrap();
    assert!(err.is_none());
    assert_eq!(outcomes.len(), 3);
    let dump = format!("{outcomes:?}");
    assert!(dump.contains("read:a"));
    assert!(dump.contains("read:b"));
    assert!(dump.contains("read:c"));
}

#[tokio::test]
async fn wait_for_approval_rechecks_policy_revision_before_emitting_prompt() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(AskReadTool)).unwrap();
    let mut policy = PolicyEngine::safe_defaults();
    policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
        crate::policy::PolicyRule {
            id: "ask-all-read".to_owned(),
            tool_pattern: Some("ask_read".to_owned()),
            capability: None,
            action: crate::policy::PolicyAction::Ask,
            hard_deny: false,
            reason: Some("confirm".to_owned()),
        },
    ])));

    let (pipeline, mut event_rx) = make_test_pipeline(reg, policy, Vec::new());
    let spec = AskReadTool.spec();
    let call_id = ToolCallId::new("c_pre_rev").unwrap();

    // 模拟初次评估 Ask 之后、尚未发射 ApprovalRequested 之前，兄弟并行任务已授予会话放行
    let mut rev_rx = pipeline.policy_revision.subscribe();
    let _ = rev_rx.borrow_and_update();
    pipeline
        .policy
        .write()
        .await
        .approve_for_session("ask_read");
    pipeline
        .policy_revision
        .send_modify(|rev| *rev = rev.wrapping_add(1));

    let input = json!({"tag": "fast"});
    let subject = super::approval::ApprovalSubject {
        turn_id: TurnId::new(),
        call_id: &call_id,
        spec: &spec,
        input: &input,
    };
    let (record, blocked) = pipeline
        .wait_for_approval(
            &subject,
            "confirm".to_owned(),
            "always-ask".to_owned(),
            &mut rev_rx,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(record.is_none());
    assert!(blocked.is_none());
    assert!(
        event_rx.try_recv().is_err(),
        "must not emit spurious ApprovalRequested when policy revision already approved"
    );
}

struct InternalFaultReadTool;

#[async_trait::async_trait]
impl Tool for InternalFaultReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "faulty_read".to_owned(),
            description: "returns ToolError::Internal".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Internal {
            message: "secret internal stack trace".to_owned(),
        })
    }
}

struct BulkReadTool(usize);

#[async_trait::async_trait]
impl Tool for BulkReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bulk_read".to_owned(),
            description: "emits large read output".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let tag = input["tag"].as_str().unwrap_or("x");
        let line = format!("{tag}:0123456789abcdef\n");
        let reps = (self.0 / line.len()).max(1);
        Ok(ToolOutput::text(line.repeat(reps)))
    }
}

#[tokio::test]
async fn internal_tool_error_is_isolated_without_cancelling_parallel_siblings() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(InternalFaultReadTool)).unwrap();
    reg.register(Arc::new(AskReadTool)).unwrap();
    let (pipeline, mut event_rx) =
        make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());

    let calls = vec![
        ToolCall {
            id: ToolCallId::new("bad_1").unwrap(),
            name: "faulty_read".to_owned(),
            input: json!({}),
        },
        ToolCall {
            id: ToolCallId::new("good_2").unwrap(),
            name: "ask_read".to_owned(),
            input: json!({"tag": "healthy_sibling"}),
        },
    ];

    let (outcomes, failure) = pipeline
        .execute_batches(
            TurnId::new(),
            calls,
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;

    assert!(
        failure.is_none(),
        "internal tool error must be isolated, not fail the batch"
    );
    assert_eq!(outcomes.len(), 2);
    let bad_dump = format!("{:?}", outcomes[0].result_block);
    assert!(bad_dump.contains("is_error: true"));
    assert!(!bad_dump.contains("secret internal stack trace"));
    let good_dump = format!("{:?}", outcomes[1].result_block);
    assert!(good_dump.contains("is_error: false"));
    assert!(good_dump.contains("read:healthy_sibling"));

    drop(pipeline);
    let mut saw_recoverable_err = false;
    while let Some(evt) = event_rx.recv().await {
        if matches!(
            evt,
            AgentEvent::Error {
                recoverable: true,
                code: ErrorCode::Tool,
                ..
            }
        ) {
            saw_recoverable_err = true;
        }
    }
    assert!(saw_recoverable_err);
}

#[tokio::test]
async fn parallel_batch_enforces_aggregate_inline_budget_and_populates_spill_metadata() {
    let spill = tempfile::tempdir().unwrap();
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(BulkReadTool(20_000))).unwrap();
    let (mut pipeline, mut event_rx) =
        make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());
    pipeline.truncation = TruncationConfig {
        max_inline_bytes: 32 * 1024,
        spill_dir: Some(spill.path().to_path_buf()),
    };
    pipeline.max_batch_inline_bytes = 24 * 1024; // 4 parallel calls -> 6 KiB each

    let calls: Vec<ToolCall> = (0..4)
        .map(|i| ToolCall {
            id: ToolCallId::new(format!("b{i}")).unwrap(),
            name: "bulk_read".to_owned(),
            input: json!({"tag": format!("f{i}")}),
        })
        .collect();

    let (outcomes, failure) = pipeline
        .execute_batches(
            TurnId::new(),
            calls,
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    assert!(failure.is_none());
    assert_eq!(outcomes.len(), 4);

    drop(pipeline);
    let mut finished_spills = Vec::new();
    while let Some(evt) = event_rx.recv().await {
        if let AgentEvent::ToolFinished {
            call_id,
            spill_path,
            original_output_bytes,
            ..
        } = evt
        {
            finished_spills.push((call_id, spill_path, original_output_bytes));
        }
    }
    assert_eq!(finished_spills.len(), 4);
    for (_, spill_path, orig) in finished_spills {
        let path = spill_path.expect("expected spill_path on ToolFinished");
        assert!(std::path::Path::new(&path).exists());
        assert!(orig.unwrap_or(0) >= 19_000);
    }
}

struct SizedReadTool;

#[async_trait::async_trait]
impl Tool for SizedReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "sized_read".to_owned(),
            description: "returns exact-sized text payload".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let bytes = usize::try_from(input["bytes"].as_u64().unwrap_or(200)).unwrap_or(200);
        Ok(ToolOutput::text("x".repeat(bytes)))
    }
}

fn outcome_inline_text_bytes(outcome: &ToolCallOutcome) -> usize {
    let ContentBlock::ToolResult { content, .. } = &outcome.result_block else {
        return 0;
    };
    content
        .iter()
        .filter_map(|b| match b {
            ToolOutputBlock::Text { text } => Some(text.len()),
            _ => None,
        })
        .sum()
}

#[tokio::test]
async fn water_filling_preserves_large_output_alongside_small_siblings_and_caps_wide_batches() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SizedReadTool)).unwrap();
    let (mut pipeline, mut rx) = make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());
    let drain_task = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    pipeline.truncation = TruncationConfig {
        max_inline_bytes: 32 * 1024,
        spill_dir: None,
    };
    pipeline.max_batch_inline_bytes = 96 * 1024;

    // (a) 7x200B + 1x28KiB = ~29.4KiB <= 96KiB -> 28KiB 输出必须 100% 完整保留无截断
    let mut skewed_calls: Vec<ToolCall> = (0..7)
        .map(|i| ToolCall {
            id: ToolCallId::new(format!("small_{i}")).unwrap(),
            name: "sized_read".to_owned(),
            input: json!({"bytes": 200}),
        })
        .collect();
    skewed_calls.push(ToolCall {
        id: ToolCallId::new("big_one").unwrap(),
        name: "sized_read".to_owned(),
        input: json!({"bytes": 28 * 1024}),
    });
    let (skewed_outcomes, failure) = pipeline
        .execute_batches(
            TurnId::new(),
            skewed_calls,
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    assert!(failure.is_none());
    assert_eq!(skewed_outcomes.len(), 8);
    assert_eq!(outcome_inline_text_bytes(&skewed_outcomes[7]), 28 * 1024);
    assert!(!format!("{:?}", skewed_outcomes[7].result_block).contains("TruncatedNotice"));

    // (b) 30x6KiB = 180KiB > 96KiB -> 即使超过 24 路并发，总内联字节也必须严守 <= 96KiB
    let wide_calls: Vec<ToolCall> = (0..30)
        .map(|i| ToolCall {
            id: ToolCallId::new(format!("wide_{i}")).unwrap(),
            name: "sized_read".to_owned(),
            input: json!({"bytes": 6 * 1024}),
        })
        .collect();
    let (wide_outcomes, failure) = pipeline
        .execute_batches(
            TurnId::new(),
            wide_calls,
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    assert!(failure.is_none());
    assert_eq!(wide_outcomes.len(), 30);
    let total_bytes: usize = wide_outcomes.iter().map(outcome_inline_text_bytes).sum();
    assert!(
        total_bytes <= 96 * 1024,
        "expected aggregate inline bytes <= 96KiB, got {total_bytes}"
    );
    drop(pipeline);
    let _ = drain_task.await;
}

struct NamedTestTool {
    name: &'static str,
    capability: medal_protocol::CapabilityKind,
}

#[async_trait::async_trait]
impl Tool for NamedTestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: "named test tool".to_owned(),
            input_schema: json!({"type": "object"}),
            capability: self.capability,
            concurrency: medal_protocol::ConcurrencySafety::MutatingSerial,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn approval_requested_carries_core_computed_options_and_scope() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(NamedTestTool {
        name: "shell_exec",
        capability: medal_protocol::CapabilityKind::ProcessExec,
    }))
    .unwrap();
    reg.register(Arc::new(NamedTestTool {
        name: "write_file",
        capability: medal_protocol::CapabilityKind::FsWrite,
    }))
    .unwrap();

    let (mut pipeline, mut rx) = make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());
    let turn_id = TurnId::new();

    // 1. Safe single shell command gets scoped pattern + allow_auto_edit = true
    let safe_call = ToolCall {
        id: ToolCallId::new("c_safe_shell").unwrap(),
        name: "shell_exec".to_owned(),
        input: json!({"command": "cargo test -p medal-core"}),
    };
    let approvals = pipeline.approvals.clone();
    let driver = tokio::spawn(async move {
        while let Some(evt) = rx.recv().await {
            if let AgentEvent::ApprovalRequested {
                call_id, options, ..
            } = evt
            {
                let _ = approvals
                    .resolve(&call_id, ApprovalDecision::ApproveOnce)
                    .await;
                return Some(options);
            }
        }
        None
    });
    let (_, err) = pipeline
        .execute_batches(
            turn_id,
            vec![safe_call],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    assert!(err.is_none());
    let safe_opts = driver.await.unwrap().expect("expected ApprovalRequested");
    assert_eq!(
        safe_opts.session_decision,
        Some(ApprovalDecision::ApprovePatternForSession {
            pattern: "cargo test *".to_owned()
        })
    );
    assert_eq!(safe_opts.session_scope.as_deref(), Some("cargo test *"));
    assert!(safe_opts.allow_auto_edit);

    // 2. Compound shell + read_only_locked disables both session approval and auto-edit
    let (event_tx2, mut rx2) = mpsc::channel(64);
    pipeline.event_tx = event_tx2;
    pipeline.read_only_locked = true;
    let compound_call = ToolCall {
        id: ToolCallId::new("c_compound_shell").unwrap(),
        name: "shell_exec".to_owned(),
        input: json!({"command": "cargo test && echo done"}),
    };
    let approvals2 = pipeline.approvals.clone();
    let driver2 = tokio::spawn(async move {
        while let Some(evt) = rx2.recv().await {
            if let AgentEvent::ApprovalRequested {
                call_id, options, ..
            } = evt
            {
                let _ = approvals2
                    .resolve(&call_id, ApprovalDecision::ApproveOnce)
                    .await;
                return Some(options);
            }
        }
        None
    });
    let (_, err2) = pipeline
        .execute_batches(
            turn_id,
            vec![compound_call],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    assert!(err2.is_none());
    let compound_opts = driver2.await.unwrap().expect("expected ApprovalRequested");
    assert_eq!(compound_opts.session_decision, None);
    assert_eq!(compound_opts.session_scope, None);
    assert!(!compound_opts.allow_auto_edit);

    // 3. Non-shell tool allows full ApproveForSession with no shell pattern
    let (event_tx3, mut rx3) = mpsc::channel(64);
    pipeline.event_tx = event_tx3;
    pipeline.read_only_locked = false;
    let write_call = ToolCall {
        id: ToolCallId::new("c_write_file").unwrap(),
        name: "write_file".to_owned(),
        input: json!({"path": "a.txt", "content": "hi"}),
    };
    let approvals3 = pipeline.approvals.clone();
    let driver3 = tokio::spawn(async move {
        while let Some(evt) = rx3.recv().await {
            if let AgentEvent::ApprovalRequested {
                call_id, options, ..
            } = evt
            {
                let _ = approvals3
                    .resolve(&call_id, ApprovalDecision::ApproveOnce)
                    .await;
                return Some(options);
            }
        }
        None
    });
    let (_, err3) = pipeline
        .execute_batches(
            turn_id,
            vec![write_call],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    assert!(err3.is_none());
    let write_opts = driver3.await.unwrap().expect("expected ApprovalRequested");
    assert_eq!(
        write_opts.session_decision,
        Some(ApprovalDecision::ApproveForSession)
    );
    assert_eq!(write_opts.session_scope, None);
    assert!(write_opts.allow_auto_edit);
}

struct EscalatingShellTool {
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for EscalatingShellTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_exec".to_owned(),
            description: "mock shell tool that simulates sandbox denial then succeeds on retry"
                .to_owned(),
            input_schema: json!({"type": "object"}),
            capability: medal_protocol::CapabilityKind::ProcessExec,
            concurrency: medal_protocol::ConcurrencySafety::MutatingSerial,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        self.attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if input.get("allow_network").and_then(Value::as_bool) == Some(true) {
            return Ok(ToolOutput::text("exit_code: 0\n--- stdout ---\nfetched ok"));
        }
        let mut patched = input;
        patched["allow_network"] = Value::Bool(true);
        Ok(
            ToolOutput::error("exit_code: 6\n--- stderr ---\nCould not resolve host: crates.io")
                .with_sandbox_retry(crate::ports::SandboxRetryProposal {
                    reason: "outbound network blocked; retry with allow_network=true".to_owned(),
                    patched_input: patched,
                    is_bypass_sandbox: false,
                }),
        )
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sandbox_denial_triggers_in_place_approval_retry_and_respects_denial_and_locks() {
    // 1. 即使在 BypassApprovals 模式下，沙箱原地重试也必须弹出 [SANDBOX RETRY] 审批，批准后原地重试成功
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EscalatingShellTool {
        attempts: Arc::clone(&attempts),
    }))
    .unwrap();
    let policy =
        PolicyEngine::safe_defaults().with_mode(medal_protocol::PolicyMode::BypassApprovals);
    let (pipeline, mut rx) = make_test_pipeline(reg, policy, Vec::new());
    let approvals = pipeline.approvals.clone();

    let driver = tokio::spawn(async move {
        let mut saw_retry_prompt = false;
        while let Some(evt) = rx.recv().await {
            if let AgentEvent::ApprovalRequested {
                call_id,
                reason,
                input,
                options,
                ..
            } = evt
            {
                assert!(reason.starts_with("[SANDBOX RETRY]"), "{reason}");
                assert_eq!(input["allow_network"], true);
                assert_eq!(options.session_decision, None);
                saw_retry_prompt = true;
                let _ = approvals
                    .resolve(&call_id, ApprovalDecision::ApproveOnce)
                    .await;
            }
        }
        saw_retry_prompt
    });

    let call = ToolCall {
        id: ToolCallId::new("c_retry_ok").unwrap(),
        name: "shell_exec".to_owned(),
        input: json!({"command": "curl https://crates.io"}),
    };
    let (outcomes, err) = pipeline
        .execute_batches(
            TurnId::new(),
            vec![call],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    drop(pipeline);
    assert!(err.is_none());
    assert!(driver.await.unwrap(), "expected [SANDBOX RETRY] prompt");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    let dump = format!("{:?}", outcomes[0].result_block);
    assert!(dump.contains("is_error: false"), "{dump}");
    assert!(dump.contains("fetched ok"), "{dump}");
    assert!(outcomes[0].approval_record.is_some());

    // 2. 操作员拒绝原地重试时，不重跑工具，且保留首次失败原始 stderr + 拒绝说明
    let attempts2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reg2 = ToolRegistry::new();
    reg2.register(Arc::new(EscalatingShellTool {
        attempts: Arc::clone(&attempts2),
    }))
    .unwrap();
    let policy2 =
        PolicyEngine::safe_defaults().with_mode(medal_protocol::PolicyMode::BypassApprovals);
    let (pipeline2, mut rx2) = make_test_pipeline(reg2, policy2, Vec::new());
    let approvals2 = pipeline2.approvals.clone();
    let driver2 = tokio::spawn(async move {
        while let Some(evt) = rx2.recv().await {
            if let AgentEvent::ApprovalRequested { call_id, .. } = evt {
                let _ = approvals2
                    .resolve(
                        &call_id,
                        ApprovalDecision::Deny {
                            reason: Some("keep offline".to_owned()),
                        },
                    )
                    .await;
            }
        }
    });
    let call2 = ToolCall {
        id: ToolCallId::new("c_retry_deny").unwrap(),
        name: "shell_exec".to_owned(),
        input: json!({"command": "curl https://crates.io"}),
    };
    let (outcomes2, err2) = pipeline2
        .execute_batches(
            TurnId::new(),
            vec![call2],
            &MalformedInputMap::new(),
            CancellationToken::new(),
        )
        .await;
    drop(pipeline2);
    driver2.await.unwrap();
    assert!(err2.is_none());
    assert_eq!(attempts2.load(std::sync::atomic::Ordering::SeqCst), 1);
    let dump2 = format!("{:?}", outcomes2[0].result_block);
    assert!(dump2.contains("Could not resolve host"), "{dump2}");
    assert!(
        dump2.contains("declined in-place sandbox escalation"),
        "{dump2}"
    );

    // 3. read_only_locked 或 is_subagent 绝不发起原地升级重试
    for (ro, sub) in [(true, false), (false, true)] {
        let attempts3 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut reg3 = ToolRegistry::new();
        reg3.register(Arc::new(EscalatingShellTool {
            attempts: Arc::clone(&attempts3),
        }))
        .unwrap();
        let policy3 =
            PolicyEngine::safe_defaults().with_mode(medal_protocol::PolicyMode::BypassApprovals);
        let (mut pipeline3, mut rx3) = make_test_pipeline(reg3, policy3, Vec::new());
        pipeline3.read_only_locked = ro;
        pipeline3.is_subagent = sub;
        let call3 = ToolCall {
            id: ToolCallId::new("c_retry_locked").unwrap(),
            name: "shell_exec".to_owned(),
            input: json!({"command": "curl https://crates.io"}),
        };
        let (_, err3) = pipeline3
            .execute_batches(
                TurnId::new(),
                vec![call3],
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;
        drop(pipeline3);
        assert!(err3.is_none());
        assert_eq!(attempts3.load(std::sync::atomic::Ordering::SeqCst), 1);
        while let Some(evt) = rx3.recv().await {
            assert!(
                !matches!(evt, AgentEvent::ApprovalRequested { .. }),
                "must not request retry approval when read_only={ro} is_subagent={sub}"
            );
        }
    }
}

mod delegated {
    use super::*;
    use crate::approval::{
        ApprovalProvider, ApprovalRequest, ApprovalRouter, ReviewDecision, ReviewError,
        ReviewResponse,
    };
    use medal_protocol::{
        ApprovalId, TokenUsage,
        policy::{ApprovalKind, ReviewOutcome},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture;
    #[async_trait::async_trait]
    impl ApprovalProvider for Fixture {
        fn name(&self) -> &'static str {
            "fixture"
        }
        async fn review(
            &self,
            request: &ApprovalRequest<'_>,
        ) -> Result<(ReviewResponse, TokenUsage), ReviewError> {
            assert!(matches!(
                request.kind,
                ApprovalKind::ToolCall | ApprovalKind::NetworkAccess
            ));
            let command = request.tool.input["command"].as_str().unwrap();
            if command == "wait" {
                std::future::pending::<()>().await;
            }
            Ok((
                ReviewResponse {
                    approval_id: if command == "wrong" {
                        ApprovalId::new()
                    } else {
                        request.approval_id
                    },
                    version: 1,
                    decision: match command {
                        "deny" => ReviewDecision::Deny,
                        "deny_net" if request.kind == ApprovalKind::NetworkAccess => {
                            ReviewDecision::Deny
                        }
                        "unsure" => ReviewDecision::Escalate,
                        _ => ReviewDecision::ApproveOnce,
                    },
                    reason: "fixture".into(),
                    suggestion: None,
                },
                TokenUsage::default(),
            ))
        }
    }

    fn setup() -> (ToolPipeline, mpsc::Receiver<AgentEvent>) {
        let (mut p, rx) =
            make_test_pipeline(ToolRegistry::new(), PolicyEngine::safe_defaults(), vec![]);
        p.user_intent = "build the project".into();
        p.approvals.router = Some(ApprovalRouter {
            provider: Arc::new(Fixture),
            timeout: Duration::from_millis(100),
            human_fallback: vec![],
        });
        (p, rx)
    }

    fn shell() -> ToolSpec {
        NamedTestTool {
            name: "shell_exec",
            capability: medal_protocol::CapabilityKind::ProcessExec,
        }
        .spec()
    }

    #[tokio::test]
    async fn only_matching_single_use_decisions_execute() {
        let (p, mut rx) = setup();
        let spec = shell();
        let cancel = CancellationToken::new();
        let id = ToolCallId::new("repeat").unwrap();
        let mut ids = std::collections::HashSet::new();
        for (input, expected) in [
            (json!({"command":"build"}), ReviewOutcome::ApproveOnce),
            (json!({"command":"deny"}), ReviewOutcome::Deny),
            (json!({"command":"wrong"}), ReviewOutcome::Error),
            (json!({"command":"wait"}), ReviewOutcome::Timeout),
            (json!({"command":"unsure"}), ReviewOutcome::Escalate),
            (
                json!({"command":"build","allow_network":true}),
                ReviewOutcome::ApproveOnce,
            ),
            (
                json!({"command":"deny_net","allow_network":true}),
                ReviewOutcome::Deny,
            ),
            (
                json!({"command":"build","allow_network":true,"allow_git_write":true}),
                ReviewOutcome::Restricted,
            ),
            (
                json!({"command":"build","allow_network":true,"bypass_sandbox":true}),
                ReviewOutcome::Restricted,
            ),
            (
                json!({"command":"build","allow_git_write":true}),
                ReviewOutcome::Restricted,
            ),
            (
                json!({"command":"build","bypass_sandbox":true}),
                ReviewOutcome::Restricted,
            ),
            (
                json!({"command":"echo token=abc"}),
                ReviewOutcome::Restricted,
            ),
        ] {
            let subject = super::super::approval::ApprovalSubject {
                turn_id: TurnId::new(),
                call_id: &id,
                spec: &spec,
                input: &input,
            };
            let (record, blocked) = p
                .evaluate_policy_and_approve(&subject, &cancel)
                .await
                .unwrap();
            assert_eq!(blocked.is_none(), expected == ReviewOutcome::ApproveOnce);
            let audit = record.unwrap().review.unwrap();
            assert_eq!(audit.outcome, expected);
            assert!(ids.insert(audit.approval_id));
            assert!(matches!(
                rx.try_recv(),
                Ok(AgentEvent::ApprovalReviewed { .. })
            ));
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn retry_never_consumes_first_approval() {
        let (mut p, _rx) = setup();
        let attempts = Arc::new(AtomicUsize::new(0));
        Arc::get_mut(&mut p.registry)
            .unwrap()
            .register(Arc::new(EscalatingShellTool {
                attempts: attempts.clone(),
            }))
            .unwrap();

        // Network-only retry requires a fresh approval and respects reviewer denial.
        let denied_call = ToolCall {
            id: ToolCallId::new("retry-deny").unwrap(),
            name: "shell_exec".into(),
            input: json!({"command":"deny_net"}),
        };
        let (results, error) = p
            .execute_batches(
                TurnId::new(),
                vec![denied_call],
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;
        assert!(error.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let first = results[0]
            .approval_record
            .as_ref()
            .unwrap()
            .review
            .as_ref()
            .unwrap();
        let retry = results[0].extra_approval_records[0]
            .review
            .as_ref()
            .unwrap();
        assert_ne!(first.approval_id, retry.approval_id);
        assert_eq!(retry.kind, ApprovalKind::NetworkAccess);
        assert_eq!(retry.outcome, ReviewOutcome::Deny);

        // When reviewer approves the fresh NetworkAccess retry, execution proceeds once.
        let allowed_call = ToolCall {
            id: ToolCallId::new("retry-allow").unwrap(),
            name: "shell_exec".into(),
            input: json!({"command":"build"}),
        };
        let (results, error) = p
            .execute_batches(
                TurnId::new(),
                vec![allowed_call],
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;
        assert!(error.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        let first = results[0]
            .approval_record
            .as_ref()
            .unwrap()
            .review
            .as_ref()
            .unwrap();
        let retry = results[0].extra_approval_records[0]
            .review
            .as_ref()
            .unwrap();
        assert_ne!(first.approval_id, retry.approval_id);
        assert_eq!(retry.kind, ApprovalKind::NetworkAccess);
        assert_eq!(retry.outcome, ReviewOutcome::ApproveOnce);
    }

    #[tokio::test]
    async fn stale_or_cancelled_approval_cannot_execute() {
        let (p, _rx) = setup();
        let spec = shell();
        let cancel = CancellationToken::new();
        let id = ToolCallId::new("wait").unwrap();
        let input = json!({"command":"wait"});
        let review = || async {
            let subject = super::super::approval::ApprovalSubject {
                turn_id: TurnId::new(),
                call_id: &id,
                spec: &spec,
                input: &input,
            };
            p.evaluate_policy_and_approve(&subject, &cancel).await
        };
        let (result, ()) = tokio::join!(review(), async {
            tokio::task::yield_now().await;
            p.policy_revision.send_modify(|r| *r += 1);
        });
        let (record, blocked) = result.unwrap();
        assert!(blocked.is_some());
        assert_eq!(
            record.unwrap().review.unwrap().outcome,
            ReviewOutcome::Stale
        );
        let (result, ()) = tokio::join!(review(), async {
            tokio::task::yield_now().await;
            cancel.cancel();
        });
        assert!(matches!(result, Err(CoreError::Cancelled)));
    }
}
