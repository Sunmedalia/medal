//! 流式 REPL 与单次执行驱动器：处理 Ctrl-C 优雅打断、交互式工具审批与斜杠命令。

use std::io::{self, Write};
use std::time::Duration;

use medal_core::{SessionHandle, SessionStore};
use medal_protocol::{AgentEvent, ApprovalDecision, EntryId, PolicyMode, StopReason};
use medal_store::JsonlSessionStore;
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;
use tokio::sync::mpsc;

use crate::catalog_cache::default_medal_home;
use crate::config::{ResolvedConfig, parse_policy_mode};
use crate::error::CliError;
use crate::render::{TerminalRenderer, Theme, format_policy_mode};
use crate::wiring::WiredSession;

/// 运行期遇到 [`AgentEvent::ApprovalRequested`] 时的审批处理器策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalHandler {
    /// 从标准输入交互式询问用户 `[y] once / [s] session / [N] deny`。
    Interactive,
    /// 自动单次放行（用于 `--auto-approve` 非交互脚本场景，仍受策略 `Deny` 与 `HardDeny` 约束）。
    AutoApprove,
    /// 无条件拒绝一切需要人工确认的工具调用（用于严格只读无人值守场景）。
    DenyAll,
}

/// 驱动单个 Turn 的完整事件循环，支持 `Ctrl-C` 中断当前 Turn 而不退出整个 REPL。
pub async fn drive_turn<W: Write>(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut TerminalRenderer<W>,
    approval: ApprovalHandler,
) -> Result<StopReason, CliError> {
    let mut cancel_sent = false;

    loop {
        tokio::select! {
            ctrl = tokio::signal::ctrl_c(), if !cancel_sent => {
                if ctrl.is_ok() {
                    cancel_sent = true;
                    let _ = renderer.write_notice("cancelling current turn...");
                    let _ = handle.cancel().await;
                }
            }
            maybe_evt = events.recv() => {
                let Some(evt) = maybe_evt else {
                    return Err(CliError::Config(
                        "session event channel closed before TurnCompleted".to_owned(),
                    ));
                };

                renderer.render_event(&evt)?;
                match evt {
                    AgentEvent::ApprovalRequested { call_id, .. } => {
                        let decision = resolve_approval(approval).await;
                        handle.approve_tool(call_id, decision).await?;
                    }
                    AgentEvent::TurnCompleted { stop_reason, .. } => {
                        return Ok(stop_reason);
                    }
                    AgentEvent::Error {
                        recoverable: false,
                        message,
                        ..
                    } => {
                        return Err(CliError::Config(message));
                    }
                    _ => {}
                }
            }
        }
    }
}

/// 以非交互单次运行模式提交一条提示词并等待其完成后优雅停机。
pub async fn run_oneshot<W: Write>(
    prompt: String,
    mut wired: WiredSession,
    renderer: &mut TerminalRenderer<W>,
    approval: ApprovalHandler,
) -> Result<StopReason, CliError> {
    wired.handle.prompt(prompt).await?;
    let stop_reason = drive_turn(&wired.handle, &mut wired.events, renderer, approval).await?;
    let _ = wired.handle.shutdown().await;
    match stop_reason {
        StopReason::Failed => Err(CliError::TurnFailed),
        StopReason::MaxSteps => Err(CliError::MaxSteps),
        _ => Ok(stop_reason),
    }
}

struct ReplState {
    handle: SessionHandle,
    events: mpsc::Receiver<AgentEvent>,
    session_id: medal_protocol::SessionId,
    head_entry_id: Option<EntryId>,
    policy_mode: PolicyMode,
}

enum SlashOutcome {
    Continue,
    Exit,
}

/// 启动交互式流式终端 REPL，支持多轮对话、斜杠控制命令、审批交互与历史记忆。
pub async fn run_repl(cfg: &ResolvedConfig, wired: WiredSession) -> Result<(), CliError> {
    let mut state = ReplState {
        handle: wired.handle,
        events: wired.events,
        session_id: wired.session_id,
        head_entry_id: wired.head_entry_id,
        policy_mode: cfg.policy_mode,
    };
    let mut renderer = TerminalRenderer::new(
        io::stdout(),
        Theme::new(cfg.use_color),
        cfg.catalog_entry.pricing,
    );
    renderer.print_banner(cfg, state.session_id)?;

    let history_path = default_medal_home().join("history.txt");
    let mut editor = Some(DefaultEditor::new().map_err(|err| CliError::Parse(err.to_string()))?);
    if let Some(ed) = editor.as_mut() {
        let _ = ed.load_history(&history_path);
    }

    loop {
        let prompt_str = format!("medal({})> ", format_policy_mode(state.policy_mode));
        let Some(mut ed) = editor.take() else {
            return Err(CliError::Config("readline editor unavailable".to_owned()));
        };

        let (returned_ed, read_res) = tokio::task::spawn_blocking(move || {
            let line = ed.readline(&prompt_str);
            (ed, line)
        })
        .await
        .map_err(|err| CliError::Config(format!("readline worker failed: {err}")))?;
        editor = Some(returned_ed);

        match read_res {
            Ok(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(ed) = editor.as_mut() {
                    let _ = ed.add_history_entry(trimmed);
                }

                if trimmed.starts_with('/') {
                    match handle_slash_command(trimmed, cfg, &mut state, &mut renderer).await? {
                        SlashOutcome::Continue => {}
                        SlashOutcome::Exit => break,
                    }
                } else {
                    state.handle.prompt(trimmed).await?;
                    let _ = drive_turn(
                        &state.handle,
                        &mut state.events,
                        &mut renderer,
                        ApprovalHandler::Interactive,
                    )
                    .await?;
                }
            }
            Err(ReadlineError::Interrupted) => {
                renderer.write_notice("Ctrl-C at prompt (use /exit or Ctrl-D to quit)")?;
            }
            Err(ReadlineError::Eof) => break,
            Err(err) => return Err(CliError::Parse(err.to_string())),
        }
    }

    if let Some(ed) = editor.as_mut() {
        if let Some(parent) = history_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = ed.save_history(&history_path);
    }
    let _ = state.handle.shutdown().await;
    Ok(())
}

async fn resolve_approval(handler: ApprovalHandler) -> ApprovalDecision {
    match handler {
        ApprovalHandler::AutoApprove => ApprovalDecision::ApproveOnce,
        ApprovalHandler::DenyAll => ApprovalDecision::Deny {
            reason: Some("denied by non-interactive policy".to_owned()),
        },
        ApprovalHandler::Interactive => prompt_approval_stdin().await,
    }
}

async fn prompt_approval_stdin() -> ApprovalDecision {
    tokio::task::spawn_blocking(|| {
        let mut stderr = io::stderr();
        let _ = write!(
            stderr,
            "  Approve tool? [y] once / [s] session / [N] deny: "
        );
        let _ = stderr.flush();

        let mut input = String::new();
        if io::stdin().read_line(&mut input).is_err() {
            return ApprovalDecision::Deny {
                reason: Some("failed to read approval from stdin".to_owned()),
            };
        }
        match input.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => ApprovalDecision::ApproveOnce,
            "s" | "session" | "a" => ApprovalDecision::ApproveForSession,
            _ => ApprovalDecision::Deny {
                reason: Some("denied by user in CLI prompt".to_owned()),
            },
        }
    })
    .await
    .unwrap_or_else(|_| ApprovalDecision::Deny {
        reason: Some("approval prompt task aborted".to_owned()),
    })
}

async fn handle_slash_command(
    raw: &str,
    cfg: &ResolvedConfig,
    state: &mut ReplState,
    renderer: &mut TerminalRenderer<io::Stdout>,
) -> Result<SlashOutcome, CliError> {
    let mut parts = raw.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());

    match cmd {
        "/exit" | "/quit" => return Ok(SlashOutcome::Exit),
        "/help" => {
            renderer.write_notice(
                "Commands: /help | /status | /mode <name> | /compact [focus] | /fork <entry_id> | /sessions | /exit",
            )?;
        }
        "/status" => print_status(cfg, state, renderer)?,
        "/mode" => {
            let Some(mode_arg) = arg else {
                renderer.write_notice(&format!(
                    "current policy mode: {}",
                    format_policy_mode(state.policy_mode)
                ))?;
                return Ok(SlashOutcome::Continue);
            };
            let target_mode = parse_policy_mode(mode_arg)?;
            state.handle.set_policy_mode(target_mode).await?;
            if let Some(mode) = drain_local_ack(&mut state.events, renderer, |evt| match evt {
                AgentEvent::PolicyModeChanged { current, .. } => Some(*current),
                _ => None,
            })
            .await?
            {
                state.policy_mode = mode;
            }
        }
        "/compact" => {
            state.handle.compact(arg.map(str::to_owned)).await?;
            let ack = drain_control_ack(&mut state.events, renderer, |evt| match evt {
                AgentEvent::ContextCompacted { checkpoint_id, .. } => Some(*checkpoint_id),
                _ => None,
            });
            // 压缩可能需要多次模型调用。取消后仍须消费本次响应，避免污染下一次命令。
            tokio::pin!(ack);
            let result = tokio::select! {
                res = &mut ack => res?,
                ctrl = tokio::signal::ctrl_c() => {
                    ctrl?;
                    state.handle.cancel().await?;
                    ack.await?
                }
            };
            if let Some(checkpoint) = result {
                state.head_entry_id = Some(checkpoint);
            }
        }
        "/fork" => {
            let Some(entry_raw) = arg else {
                renderer.write_notice("usage: /fork <entry_id>")?;
                return Ok(SlashOutcome::Continue);
            };
            let target_entry: EntryId = entry_raw
                .parse()
                .map_err(|err| CliError::Parse(format!("invalid entry id '{entry_raw}': {err}")))?;
            state.handle.fork(target_entry).await?;
            if let Some(head) = drain_local_ack(&mut state.events, renderer, |evt| match evt {
                AgentEvent::SessionForked { new_head_id, .. } => Some(*new_head_id),
                _ => None,
            })
            .await?
            {
                state.head_entry_id = Some(head);
            }
        }
        "/sessions" => {
            let store = JsonlSessionStore::new(&cfg.session_dir);
            let metas = store.list_sessions().await?;
            if metas.is_empty() {
                renderer.write_notice("no saved sessions found")?;
            } else {
                for m in metas.into_iter().take(10) {
                    let title = m.title.as_deref().unwrap_or("(untitled)");
                    renderer.write_notice(&format!(
                        "{} | {} | entries={} | {}",
                        m.id, m.model, m.entry_count, title
                    ))?;
                }
            }
        }
        other => {
            renderer.write_notice(&format!("unknown command '{other}'; type /help"))?;
        }
    }

    Ok(SlashOutcome::Continue)
}

fn print_status(
    cfg: &ResolvedConfig,
    state: &ReplState,
    renderer: &mut TerminalRenderer<io::Stdout>,
) -> Result<(), CliError> {
    let usage = renderer.total_session_usage();
    let cost_str = renderer.pricing().map_or_else(String::new, |p| {
        format!(" | ~${:.4}", p.estimate_cost_usd(usage))
    });
    renderer.write_notice(&format!(
        "session={} | head={:?} | model={} ({:?}) | mode={} | sandbox={} | total_tokens={}{cost_str}",
        state.session_id,
        state.head_entry_id,
        cfg.model_id,
        cfg.catalog_entry.protocol,
        format_policy_mode(state.policy_mode),
        cfg.sandbox_enabled,
        usage.total_tokens()
    ))
}

async fn drain_control_ack<T, F, W: Write>(
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut TerminalRenderer<W>,
    mut match_fn: F,
) -> Result<Option<T>, CliError>
where
    F: FnMut(&AgentEvent) -> Option<T>,
{
    while let Some(evt) = events.recv().await {
        renderer.render_event(&evt)?;
        if let Some(val) = match_fn(&evt) {
            return Ok(Some(val));
        }
        if let AgentEvent::Error {
            message,
            recoverable,
            ..
        } = evt
        {
            return if recoverable {
                Ok(None)
            } else {
                Err(CliError::Config(message))
            };
        }
    }
    Err(CliError::Config(
        "session closed before control command acknowledged".to_owned(),
    ))
}

async fn drain_local_ack<T, F, W: Write>(
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut TerminalRenderer<W>,
    match_fn: F,
) -> Result<Option<T>, CliError>
where
    F: FnMut(&AgentEvent) -> Option<T>,
{
    tokio::time::timeout(
        Duration::from_secs(10),
        drain_control_ack(events, renderer, match_fn),
    )
    .await
    .map_err(|_| {
        CliError::Config("timed out waiting for runtime control command response".to_owned())
    })?
}
