use std::path::Path;
use std::sync::Arc;

use clap::Parser;
use medal_core::{Hook, PathAccess, SubagentModelResolver, ToolContext};
use medal_protocol::{SessionId, StopReason, TodoItem, TodoStatus, TokenUsage, ToolCallId, TurnId};
use medal_provider::ModelCatalog;
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::tools::{
    CatalogSubagentModelResolver, SubagentFileTrackerPool, SubagentTrackerCleanupHook,
    build_subagent_base_registry,
};
use super::*;
use crate::auth::AuthStore;
use crate::cli::Cli;
use crate::config::resolve_config_with_auth;

#[tokio::test]
async fn file_read_tracker_and_todo_store_persist_across_session_rebuild() {
    let ws = tempdir().unwrap();
    let file_path = ws.path().join("hello.txt");
    std::fs::write(&file_path, "hello world\n").unwrap();

    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.path().to_str().unwrap(),
        "--ephemeral",
        "--no-sandbox",
    ]);
    let cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    let (provider, _) = build_provider_for_interactive(&cfg).unwrap();
    let opts = SessionWiringOptions {
        interactive: false,
        auto_title: false,
        catalog: Some(ModelCatalog::builtin()),
        auth_store: Some(AuthStore::default()),
        global_cfg: None,
        project_cfg: None,
    };

    let wired = spawn_wired_session_with_options(&cfg, Arc::clone(&provider), None, None, &opts)
        .await
        .unwrap();

    // Populate FileReadTracker and TodoStore prior to rebuild
    let canon = std::fs::canonicalize(&file_path).unwrap();
    let meta = std::fs::metadata(&canon).unwrap();
    wired.file_tracker().record(&canon, &meta);
    wired.todo_store().set(vec![TodoItem {
        id: "t1".to_owned(),
        content: "keep across rebuild".to_owned(),
        status: TodoStatus::InProgress,
    }]);

    // Rebuild registry (simulating /model or sandbox hot reload)
    let sandbox = build_sandbox_with_spill(&cfg, wired.spill_dir_path()).unwrap();
    let policy = build_policy_engine(&cfg);
    let (rebuilt_registry, _) = wired
        .rebuild_registry_and_compactor(&cfg, &provider, &sandbox, &policy, &opts)
        .await
        .unwrap();

    // Verify edit_file detects an external modification after rebuild (proving the tracker was NOT reset!)
    std::fs::write(&file_path, "externally modified content!\n").unwrap();
    let edit_tool = rebuilt_registry.get("edit_file").expect("edit_file");
    let (prog_tx, _prog_rx) = mpsc::channel(4);
    let ctx = ToolContext {
        session_id: wired.session_id,
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("c1").unwrap(),
        workspace_root: cfg.workspace_root.clone(),
        sandbox: Arc::clone(&sandbox),
        cancel: CancellationToken::new(),
        progress: medal_core::ProgressSender::new(prog_tx),
        user_question: None,
    };
    let stale_err = edit_tool
        .execute(
            ctx,
            json!({
                "path": "hello.txt",
                "old_text": "modified",
                "new_text": "medal"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        stale_err.to_string().contains("modified")
            || stale_err.to_string().contains("stale")
            || stale_err.to_string().contains("changed"),
        "expected stale-file rejection proving FileReadTracker survived rebuild, got: {stale_err}"
    );

    // Verify todo_read still sees items after rebuild
    let todo_read = rebuilt_registry.get("todo_read").expect("todo_read");
    let (prog_tx2, _prog_rx2) = mpsc::channel(4);
    let ctx2 = ToolContext {
        session_id: wired.session_id,
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("c2").unwrap(),
        workspace_root: cfg.workspace_root.clone(),
        sandbox,
        cancel: CancellationToken::new(),
        progress: medal_core::ProgressSender::new(prog_tx2),
        user_question: None,
    };
    let todo_out = todo_read.execute(ctx2, json!({})).await.unwrap();
    let todo_text = format!("{:?}", todo_out.content);
    assert!(todo_text.contains("keep across rebuild"));

    // clear_file_tracker empties the tracker cleanly
    assert_eq!(wired.file_tracker().len(), 1);
    wired.clear_file_tracker();
    assert!(wired.file_tracker().is_empty());

    wired.shutdown().await;
}

#[test]
fn subagent_model_resolver_returns_actionable_error_instead_of_swallowing() {
    let ws = tempdir().unwrap();
    let cli = Cli::parse_from(["medal", "-C", ws.path().to_str().unwrap(), "--no-sandbox"]);
    let base_cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    let (base_provider, _) = build_provider_for_interactive(&base_cfg).unwrap();

    let resolver = CatalogSubagentModelResolver {
        base_cfg,
        base_provider,
        shared_http_client: None,
        catalog: ModelCatalog::builtin(),
        auth_store: AuthStore::default(),
        global_cfg: None,
        project_cfg: None,
    };

    // Empty model spec -> explicit error
    let empty_err = resolver.resolve("   ").unwrap_err();
    assert!(empty_err.to_string().contains("must not be empty"));

    // Explicit unknown model without base_url -> explicit actionable error (NOT Ok(None)!)
    let unknown_err = resolver
        .resolve("unknown-vendor/no-such-model")
        .unwrap_err();
    assert!(
        unknown_err
            .to_string()
            .contains("failed to initialize provider for subagent model"),
        "unexpected error: {unknown_err}"
    );

    // Cross-provider model without API key -> explicit actionable error
    let unauth_err = resolver.resolve("openai/gpt-6.3-astra").unwrap_err();
    assert!(
        unauth_err.to_string().contains("API key")
            || unauth_err
                .to_string()
                .contains("failed to initialize provider"),
        "unexpected error: {unauth_err}"
    );
}

#[test]
fn read_only_sandbox_mode_blocks_writes_at_sandbox_layer() {
    let ws = tempdir().unwrap();
    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.path().to_str().unwrap(),
        "--sandbox",
        "read-only",
    ]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    assert!(cfg.read_only);
    // Disable OS binary dependency for portability while testing read_only_workspace wiring
    cfg.sandbox_enabled = false;
    let sb = build_sandbox_with_spill(&cfg, None).unwrap();
    assert!(
        sb.validate_path(Path::new("out.txt"), PathAccess::Write)
            .is_err()
    );
    assert!(sb.write_file_atomic(Path::new("out.txt"), b"x").is_err());
}

#[tokio::test]
async fn subagent_file_tracker_pool_isolates_sessions_and_enforces_strict_mode() {
    let ws = tempdir().unwrap();
    let file_path = ws.path().join("target.txt");
    std::fs::write(&file_path, "hello world\n").unwrap();

    let cli = Cli::parse_from(["medal", "-C", ws.path().to_str().unwrap(), "--no-sandbox"]);
    let cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    let sandbox = build_sandbox_with_spill(&cfg, None).unwrap();

    let pool = Arc::new(SubagentFileTrackerPool::new(true));
    let reg = build_subagent_base_registry(Arc::clone(&pool), None).unwrap();
    let read_tool = reg.get("read_file").expect("read_file");
    let edit_tool = reg.get("edit_file").expect("edit_file");

    let sid_a = SessionId::new();
    let sid_b = SessionId::new();
    let make_ctx = |sid: SessionId| {
        let (prog_tx, _prog_rx) = mpsc::channel(4);
        ToolContext {
            session_id: sid,
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c1").unwrap(),
            workspace_root: cfg.workspace_root.clone(),
            sandbox: Arc::clone(&sandbox),
            cancel: CancellationToken::new(),
            progress: medal_core::ProgressSender::new(prog_tx),
            user_question: None,
        }
    };

    // Subagent A reads target.txt
    read_tool
        .execute(make_ctx(sid_a), json!({ "path": "target.txt" }))
        .await
        .unwrap();

    // Subagent B has NOT read target.txt -> strict read-before-edit must reject it!
    let err_b = edit_tool
        .execute(
            make_ctx(sid_b),
            json!({
                "path": "target.txt",
                "old_text": "hello",
                "new_text": "hi"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        err_b.to_string().contains("has not been read"),
        "expected strict read-before-edit rejection for sibling subagent, got: {err_b}"
    );

    // Subagent A CAN edit target.txt because it read it
    edit_tool
        .execute(
            make_ctx(sid_a),
            json!({
                "path": "target.txt",
                "old_text": "hello",
                "new_text": "hi"
            }),
        )
        .await
        .unwrap();

    // Cleanup hook removes subagent A's tracker after turn completion
    let hook = SubagentTrackerCleanupHook {
        pool: Arc::clone(&pool),
    };
    hook.after_turn(
        sid_a,
        TurnId::new(),
        TokenUsage::default(),
        StopReason::EndTurn,
    )
    .await
    .unwrap();
    assert!(!pool.trackers.read().unwrap().contains_key(&sid_a));
}
