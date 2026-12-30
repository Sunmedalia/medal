//! 流式 REPL 与单次执行驱动器：处理 Ctrl-C 优雅打断、交互式工具审批、快捷语法与斜杠命令。

use std::io::{self, Write};
use std::path::Path;

use medal_core::SessionHandle;
use medal_protocol::{
    AgentEvent, ApprovalDecision, PolicyMode, StopReason, ThinkingConfig, UserQuestionRequest,
    UserQuestionResponse,
};
use rustyline::config::CompletionType;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{Config as EditorConfig, Editor};
use tokio::sync::mpsc;

use crate::catalog_cache::default_medal_home;
use crate::commands::CommandAction;
use crate::config::{FileConfig, ResolvedConfig};
use crate::controller::SessionController;
use crate::editor::{MedalHelper, normalize_multiline_submission};
use crate::error::CliError;
use crate::input::{ParsedInput, expand_at_mentions, parse_user_input, run_local_shell};
use crate::output::HeadlessSink;
use crate::render::{TerminalRenderer, Theme, format_policy_mode};
use crate::wiring::WiredSession;

/// 运行期遇到 [`AgentEvent::ApprovalRequested`] 时的审批处理器策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalHandler {
    /// 从标准输入交互式询问用户 `[y] once / [s] session / [e] auto-edit / [N] deny`。
    Interactive,
    /// 自动单次放行（用于 `--auto-approve` 非交互脚本场景，仍受策略 `Deny` 与 `HardDeny` 约束）。
    AutoApprove,
    /// 无条件拒绝一切需要人工确认的工具调用（用于严格只读无人值守场景）。
    DenyAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InteractiveChoice {
    Decision(ApprovalDecision),
    SwitchToAutoEditAndApprove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedApprovalReply {
    Choice(InteractiveChoice),
    RetrySessionUnavailable,
    RetryAutoEditBlocked,
}

/// 驱动单个 Turn 的完整事件循环，支持 `Ctrl-C` 中断当前 Turn 而不退出整个 REPL。
pub async fn drive_turn<W: Write>(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut TerminalRenderer<W>,
    approval: ApprovalHandler,
) -> Result<StopReason, CliError> {
    drive_turn_rendered(handle, events, renderer, approval, None).await
}

/// 直接驱动 [`HeadlessSink`] 进行无头单次或流式 JSON 输出（支持 `-o` 与 `--output-format`）。
pub async fn drive_turn_with_sink<W: Write>(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    sink: &mut HeadlessSink<W>,
    approval: ApprovalHandler,
    on_auto_edit: Option<&mut PolicyMode>,
) -> Result<StopReason, CliError> {
    drive_turn_inner(handle, events, sink, approval, on_auto_edit, false).await
}

async fn drive_turn_inner<W: Write>(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    sink: &mut HeadlessSink<W>,
    approval: ApprovalHandler,
    mut on_auto_edit: Option<&mut PolicyMode>,
    read_only: bool,
) -> Result<StopReason, CliError> {
    let mut cancel_sent = false;

    loop {
        tokio::select! {
            ctrl = tokio::signal::ctrl_c(), if !cancel_sent => {
                if ctrl.is_ok() {
                    cancel_sent = true;
                    let _ = sink.write_notice("cancelling current turn...");
                    let _ = handle.cancel().await;
                }
            }
            maybe_evt = events.recv() => {
                let Some(evt) = maybe_evt else {
                    return Err(CliError::Config(
                        "session event channel closed before TurnCompleted".to_owned(),
                    ));
                };

                sink.on_event(&evt)?;
                match evt {
                    AgentEvent::ApprovalRequested {
                        call_id,
                        tool_name,
                        input,
                        ..
                    } => {
                        match resolve_approval(approval, &tool_name, &input, read_only).await {
                            InteractiveChoice::Decision(decision) => {
                                handle.approve_tool(call_id, decision).await?;
                            }
                            InteractiveChoice::SwitchToAutoEditAndApprove if read_only => {
                                let _ = sink.write_notice(
                                    "cannot switch to auto-edit under --sandbox read-only",
                                );
                                handle
                                    .approve_tool(
                                        call_id,
                                        ApprovalDecision::Deny {
                                            reason: Some(
                                                "auto-edit disabled by --sandbox read-only"
                                                    .to_owned(),
                                            ),
                                        },
                                    )
                                    .await?;
                            }
                            InteractiveChoice::SwitchToAutoEditAndApprove => {
                                handle.set_policy_mode(PolicyMode::AutoEdit).await?;
                                handle
                                    .approve_tool(call_id, ApprovalDecision::ApproveOnce)
                                    .await?;
                            }
                        }
                    }
                    AgentEvent::UserQuestionRequested {
                        call_id, request, ..
                    } => {
                        let response = resolve_user_question(approval, request).await;
                        handle.answer_user_question(call_id, response).await?;
                    }
                    AgentEvent::PolicyModeChanged { current, .. } => {
                        if let Some(mode_ref) = on_auto_edit.as_deref_mut() {
                            *mode_ref = current;
                        }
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

/// 在已装配的 [`TerminalRenderer`] 上驱动一轮交互/单次对话。
pub async fn drive_turn_rendered<W: Write>(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut TerminalRenderer<W>,
    approval: ApprovalHandler,
    on_auto_edit: Option<&mut PolicyMode>,
) -> Result<StopReason, CliError> {
    drive_turn_rendered_with_read_only(handle, events, renderer, approval, on_auto_edit, false)
        .await
}

async fn drive_turn_rendered_with_read_only<W: Write>(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut TerminalRenderer<W>,
    approval: ApprovalHandler,
    mut on_auto_edit: Option<&mut PolicyMode>,
    read_only: bool,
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
                    AgentEvent::ApprovalRequested {
                        call_id,
                        tool_name,
                        input,
                        ..
                    } => {
                        match resolve_approval(approval, &tool_name, &input, read_only).await {
                            InteractiveChoice::Decision(decision) => {
                                handle.approve_tool(call_id, decision).await?;
                            }
                            InteractiveChoice::SwitchToAutoEditAndApprove if read_only => {
                                let _ = renderer.write_notice(
                                    "cannot switch to auto-edit under --sandbox read-only",
                                );
                                handle
                                    .approve_tool(
                                        call_id,
                                        ApprovalDecision::Deny {
                                            reason: Some(
                                                "auto-edit disabled by --sandbox read-only"
                                                    .to_owned(),
                                            ),
                                        },
                                    )
                                    .await?;
                            }
                            InteractiveChoice::SwitchToAutoEditAndApprove => {
                                handle.set_policy_mode(PolicyMode::AutoEdit).await?;
                                handle
                                    .approve_tool(call_id, ApprovalDecision::ApproveOnce)
                                    .await?;
                            }
                        }
                    }
                    AgentEvent::UserQuestionRequested {
                        call_id, request, ..
                    } => {
                        let response = resolve_user_question(approval, request).await;
                        handle.answer_user_question(call_id, response).await?;
                    }
                    AgentEvent::PolicyModeChanged { current, .. } => {
                        if let Some(mode_ref) = on_auto_edit.as_deref_mut() {
                            *mode_ref = current;
                        }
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

/// 以非交互单次运行模式提交一条提示词并等待其完成后优雅停机（兼容旧签名）。
pub async fn run_oneshot<W: Write>(
    prompt: String,
    mut wired: WiredSession,
    renderer: &mut TerminalRenderer<W>,
    approval: ApprovalHandler,
) -> Result<StopReason, CliError> {
    if let Err(err) = wired.handle.prompt(prompt).await {
        wired.shutdown().await;
        return Err(err.into());
    }
    let res = drive_turn_rendered(&wired.handle, &mut wired.events, renderer, approval, None).await;
    wired.shutdown().await;
    let stop_reason = res?;
    match stop_reason {
        StopReason::Failed => Err(CliError::TurnFailed),
        StopReason::MaxSteps => Err(CliError::MaxSteps),
        _ => Ok(stop_reason),
    }
}

/// 使用 [`HeadlessSink`] 执行单次无头运行并返回 `(StopReason, last_message_text)`。
pub async fn run_oneshot_with_sink<W: Write>(
    prompt: String,
    mut wired: WiredSession,
    sink: &mut HeadlessSink<W>,
    approval: ApprovalHandler,
) -> Result<StopReason, CliError> {
    if let Err(err) = wired.handle.prompt(prompt).await {
        wired.shutdown().await;
        return Err(err.into());
    }
    let res = drive_turn_with_sink(&wired.handle, &mut wired.events, sink, approval, None).await;
    wired.shutdown().await;
    let stop_reason = res?;
    Ok(stop_reason)
}

/// 启动交互式流式终端 REPL，支持多轮对话、Tab 补全、`@file`、`!shell`、审批交互与 25+ 斜杠命令。
pub async fn run_repl(
    cfg: &ResolvedConfig,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
    catalog: medal_provider::ModelCatalog,
    wired: WiredSession,
    initial_prompt: Option<String>,
) -> Result<(), CliError> {
    let mut ctrl = SessionController::new(wired, cfg.clone(), global_cfg, project_cfg, catalog);
    let result = run_repl_loop(&mut ctrl, cfg, initial_prompt).await;
    // 无论正常退出、EOF 还是任意早期错误路径，都确保后台进程组与运行时优雅回收。
    ctrl.wired.shutdown().await;
    result
}

async fn run_repl_loop(
    ctrl: &mut SessionController,
    cfg: &ResolvedConfig,
    initial_prompt: Option<String>,
) -> Result<(), CliError> {
    let mut renderer = TerminalRenderer::new(
        io::stdout(),
        Theme::new(cfg.use_color),
        cfg.catalog_entry.pricing,
    );
    renderer.print_banner(
        &ctrl.cfg,
        ctrl.wired.session_id,
        ctrl.registry.custom_command_count(),
    )?;

    if let Some(first_prompt) = initial_prompt
        && !first_prompt.trim().is_empty()
    {
        submit_prompt_input(&first_prompt, None, None, None, None, ctrl, &mut renderer).await?;
    }

    let history_path = default_medal_home().join("history.txt");
    let ed_cfg = EditorConfig::builder()
        .completion_type(CompletionType::List)
        .build();
    let mut ed = Editor::<MedalHelper, DefaultHistory>::with_config(ed_cfg)
        .map_err(|err| CliError::Parse(err.to_string()))?;
    ed.set_helper(Some(MedalHelper::new(
        ctrl.completion_state(),
        cfg.use_color,
    )));
    if !cfg.ephemeral {
        let _ = ed.load_history(&history_path);
    }
    let mut editor = Some(ed);

    let loop_res: Result<(), CliError> = async {
        loop {
            let prompt_str = format!("medal({})> ", format_policy_mode(ctrl.policy_mode));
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
                Ok(raw_line) => {
                    let normalized = normalize_multiline_submission(&raw_line);
                    if normalized.trim().is_empty() {
                        continue;
                    }
                    if let Some(ed) = editor.as_mut() {
                        let _ = ed.add_history_entry(normalized.trim());
                    }
                    if handle_repl_line(&normalized, ctrl, &mut renderer).await? {
                        break;
                    }
                }
                Err(ReadlineError::Interrupted) => {
                    renderer.write_notice("Ctrl-C at prompt (use /exit or Ctrl-D to quit)")?;
                }
                Err(ReadlineError::Eof) => break,
                Err(err) => return Err(CliError::Parse(err.to_string())),
            }
        }
        Ok(())
    }
    .await;

    if !cfg.ephemeral
        && let Some(ed) = editor.as_mut()
    {
        let items: Vec<String> = ed.history().iter().cloned().collect();
        if let Err(err) = crate::tui_bridge::save_history_lines(&history_path, &items) {
            tracing::warn!(%err, "failed to save REPL history");
        }
    }
    loop_res
}

async fn handle_repl_line(
    normalized: &str,
    ctrl: &mut SessionController,
    renderer: &mut TerminalRenderer<io::Stdout>,
) -> Result<bool, CliError> {
    match parse_user_input(normalized) {
        ParsedInput::Slash { name, args } => {
            match ctrl.execute_slash(&name, &args, renderer).await {
                Ok(CommandAction::Exit) => return Ok(true),
                Ok(CommandAction::SubmitPrompt {
                    prompt,
                    label,
                    temporary_mode,
                    temporary_thinking,
                    temporary_model,
                }) => {
                    submit_prompt_input(
                        &prompt,
                        label.as_deref(),
                        temporary_mode,
                        temporary_thinking,
                        temporary_model.as_deref(),
                        ctrl,
                        renderer,
                    )
                    .await?;
                }
                Ok(CommandAction::SetFullscreen(_) | CommandAction::OpenStatusBar) => {
                    renderer.write_notice(
                        "this command is only available in rich interactive TUI mode (without --no-tui)",
                    )?;
                }
                Ok(_) => {}
                Err(err) => {
                    renderer.write_notice(&format!("command error: {err}"))?;
                }
            }
        }
        ParsedInput::ShellEscape { command } => {
            if ctrl.cfg.read_only {
                renderer.write_notice("local shell disabled by --sandbox read-only")?;
            } else {
                execute_shell_escape(&command, &ctrl.cfg.workspace_root, renderer).await?;
            }
        }
        ParsedInput::Prompt { raw } => {
            submit_prompt_input(&raw, None, None, None, None, ctrl, renderer).await?;
        }
    }
    Ok(false)
}

async fn execute_shell_escape(
    command: &str,
    workspace_root: &Path,
    renderer: &mut TerminalRenderer<io::Stdout>,
) -> Result<(), CliError> {
    match run_local_shell(command, workspace_root).await {
        Ok(0) => {}
        Ok(code) => renderer.write_notice(&format!("local shell exited with code {code}"))?,
        Err(CliError::Interrupted) => renderer.write_notice("local shell interrupted")?,
        Err(err) => renderer.write_notice(&format!("local shell error: {err}"))?,
    }
    Ok(())
}

async fn submit_prompt_input(
    raw: &str,
    label: Option<&str>,
    temporary_mode: Option<PolicyMode>,
    temporary_thinking: Option<ThinkingConfig>,
    temporary_model: Option<&str>,
    ctrl: &mut SessionController,
    renderer: &mut TerminalRenderer<io::Stdout>,
) -> Result<(), CliError> {
    // 工作流在构造提示词时已展开用户参数，不再解析 Git diff、模板或附件本身。
    let prompt = if label.is_some() {
        raw.to_owned()
    } else {
        let expanded = expand_at_mentions(raw, &ctrl.cfg.workspace_root);
        for warn in &expanded.warnings {
            renderer.write_notice(warn)?;
        }
        if !expanded.attachments.is_empty() {
            let summary: Vec<String> = expanded
                .attachments
                .iter()
                .map(|a| {
                    if a.is_dir {
                        format!("{}/", a.display_path)
                    } else {
                        format!("{} ({} B)", a.display_path, a.bytes)
                    }
                })
                .collect();
            renderer.write_notice(&format!("attached: {}", summary.join(", ")))?;
        }
        expanded.final_prompt
    };
    if let Some(lbl) = label {
        renderer.write_notice(&format!("running workflow '{lbl}'"))?;
    }

    let old_mode = ctrl.policy_mode;
    let old_non_plan = ctrl.previous_non_plan_mode;
    let old_thinking = ctrl.cfg.thinking.clone();
    let old_cfg = temporary_model.map(|_| ctrl.cfg.clone());
    let mut switched = false;
    let turn_res: Result<(), CliError> = async {
        if let Some(mode) = temporary_mode {
            ctrl.set_policy_mode_live(mode, renderer).await?;
        }
        if let Some(model) = temporary_model {
            ctrl.switch_model(model, renderer).await?;
            switched = true;
        }
        if let Some(thinking) = temporary_thinking.clone() {
            ctrl.set_thinking_live(thinking, renderer).await?;
        }
        ctrl.wired.handle.prompt(prompt).await?;
        let read_only = ctrl.cfg.read_only;
        drive_turn_rendered_with_read_only(
            &ctrl.wired.handle,
            &mut ctrl.wired.events,
            renderer,
            ApprovalHandler::Interactive,
            Some(&mut ctrl.policy_mode),
            read_only,
        )
        .await?;
        ctrl.cfg.policy_mode = ctrl.policy_mode;
        Ok(())
    }
    .await;

    // 包括部分设置成功后失败的路径。恢复失败时停止 REPL，防止沿用临时权限或服务端。
    if temporary_mode.is_some() {
        if ctrl.policy_mode != old_mode {
            ctrl.set_policy_mode_live(old_mode, renderer).await?;
        }
        ctrl.previous_non_plan_mode = old_non_plan;
    }
    if switched && let Some(cfg) = old_cfg {
        ctrl.install_model(cfg, renderer).await?;
    } else if temporary_thinking.is_some() && ctrl.cfg.thinking != old_thinking {
        ctrl.set_thinking_live(old_thinking, renderer).await?;
    }
    if let Err(err) = turn_res {
        if label.is_none() {
            return Err(err);
        }
        renderer.write_notice(&format!("command turn error: {err}"))?;
    }
    Ok(())
}

async fn resolve_approval(
    handler: ApprovalHandler,
    tool_name: &str,
    input: &serde_json::Value,
    read_only: bool,
) -> InteractiveChoice {
    match handler {
        ApprovalHandler::AutoApprove => InteractiveChoice::Decision(ApprovalDecision::ApproveOnce),
        ApprovalHandler::DenyAll => InteractiveChoice::Decision(ApprovalDecision::Deny {
            reason: Some("denied by non-interactive policy".to_owned()),
        }),
        ApprovalHandler::Interactive => {
            let is_shell = matches!(tool_name, "shell_exec" | "shell_bg_start");
            let session_decision = if is_shell {
                medal_core::suggest_session_approval_scope(tool_name, input)
                    .map(|pattern| ApprovalDecision::ApprovePatternForSession { pattern })
            } else {
                Some(ApprovalDecision::ApproveForSession)
            };
            prompt_approval_stdin(session_decision, read_only).await
        }
    }
}

async fn prompt_approval_stdin(
    session_decision: Option<ApprovalDecision>,
    read_only: bool,
) -> InteractiveChoice {
    tokio::task::spawn_blocking(move || {
        let mut stderr = io::stderr();
        let edit_part = if read_only { "" } else { " / [e] auto-edit" };
        let prompt = match &session_decision {
            Some(ApprovalDecision::ApprovePatternForSession { pattern }) => format!(
                "  Approve tool? [y] once / [s] session ({pattern}){edit_part} / [N] deny (or 'n: reason'): "
            ),
            Some(_) => format!(
                "  Approve tool? [y] once / [s] session{edit_part} / [N] deny (or 'n: reason'): "
            ),
            None => format!(
                "  Approve tool? [y] once{edit_part} / [N] deny (or 'n: reason'; [s] unavailable for this shell command): "
            ),
        };

        loop {
            let _ = write!(stderr, "{prompt}");
            let _ = stderr.flush();

            let mut input = String::new();
            match io::stdin().read_line(&mut input) {
                Ok(0) => {
                    return InteractiveChoice::Decision(ApprovalDecision::Deny {
                        reason: Some("stdin closed before approval".to_owned()),
                    });
                }
                Err(_) => {
                    return InteractiveChoice::Decision(ApprovalDecision::Deny {
                        reason: Some("failed to read approval from stdin".to_owned()),
                    });
                }
                Ok(_) => {}
            }
            match parse_approval_reply(&input, session_decision.as_ref(), read_only) {
                ParsedApprovalReply::Choice(choice) => return choice,
                ParsedApprovalReply::RetrySessionUnavailable => {
                    let _ = writeln!(
                        stderr,
                        "  [s] session approval is unavailable for this shell command (compound, network, or unrestricted program); enter [y] once{} or [N] deny.",
                        if read_only { "" } else { ", [e] auto-edit," }
                    );
                }
                ParsedApprovalReply::RetryAutoEditBlocked => {
                    let _ = writeln!(
                        stderr,
                        "  warning: cannot switch to auto-edit under --sandbox read-only; enter [y] once or [N] deny."
                    );
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        InteractiveChoice::Decision(ApprovalDecision::Deny {
            reason: Some("approval prompt task aborted".to_owned()),
        })
    })
}

fn parse_approval_reply(
    raw: &str,
    session_decision: Option<&ApprovalDecision>,
    read_only: bool,
) -> ParsedApprovalReply {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "y" | "yes" => {
            ParsedApprovalReply::Choice(InteractiveChoice::Decision(ApprovalDecision::ApproveOnce))
        }
        "s" | "session" | "a" => match session_decision {
            Some(decision) => {
                ParsedApprovalReply::Choice(InteractiveChoice::Decision(decision.clone()))
            }
            None => ParsedApprovalReply::RetrySessionUnavailable,
        },
        "e" | "edit" | "auto-edit" => {
            if read_only {
                ParsedApprovalReply::RetryAutoEditBlocked
            } else {
                ParsedApprovalReply::Choice(InteractiveChoice::SwitchToAutoEditAndApprove)
            }
        }
        _ => {
            let reason = trimmed
                .strip_prefix("n:")
                .or_else(|| trimmed.strip_prefix("N:"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(|| "denied by user in CLI prompt".to_owned(), str::to_owned);
            ParsedApprovalReply::Choice(InteractiveChoice::Decision(ApprovalDecision::Deny {
                reason: Some(reason),
            }))
        }
    }
}

async fn resolve_user_question(
    handler: ApprovalHandler,
    request: UserQuestionRequest,
) -> UserQuestionResponse {
    if handler != ApprovalHandler::Interactive {
        return UserQuestionResponse {
            selected_options: Vec::new(),
            freeform_text: None,
            cancelled: true,
        };
    }
    tokio::task::spawn_blocking(move || {
        let mut stderr = io::stderr();
        let hint = if request.options.is_empty() {
            "  Answer (blank to skip): "
        } else if request.multi_select {
            if request.allow_freeform {
                "  Select option number(s) (comma-separated) or type custom answer (blank to skip): "
            } else {
                "  Select option number(s) (comma-separated, blank to skip): "
            }
        } else if request.allow_freeform {
            "  Select option number or type custom answer (blank to skip): "
        } else {
            "  Select option number (blank to skip): "
        };
        let _ = write!(stderr, "{hint}");
        let _ = stderr.flush();
        let mut input = String::new();
        if io::stdin().read_line(&mut input).is_err() {
            return UserQuestionResponse {
                selected_options: Vec::new(),
                freeform_text: None,
                cancelled: true,
            };
        }
        parse_user_question_reply(&input, &request)
    })
    .await
    .unwrap_or_else(|_| UserQuestionResponse {
        selected_options: Vec::new(),
        freeform_text: None,
        cancelled: true,
    })
}

fn parse_user_question_reply(raw: &str, request: &UserQuestionRequest) -> UserQuestionResponse {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return UserQuestionResponse {
            selected_options: Vec::new(),
            freeform_text: None,
            cancelled: true,
        };
    }
    if !request.options.is_empty() {
        let mut selected = Vec::new();
        let parts: Vec<&str> = if request.multi_select {
            trimmed.split(',').map(str::trim).collect()
        } else {
            vec![trimmed]
        };
        if parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            for &p in &parts {
                if let Ok(n) = p.parse::<usize>()
                    && n >= 1
                    && let Some(opt) = request.options.get(n - 1)
                    && !selected.contains(&opt.label)
                {
                    selected.push(opt.label.clone());
                }
            }
            if !selected.is_empty() {
                return UserQuestionResponse {
                    selected_options: selected,
                    freeform_text: None,
                    cancelled: false,
                };
            }
        }
        // 支持直接输入候选项标签（忽略大小写），同时严格尊重 allow_freeform = false
        for p in parts {
            if let Some(opt) = request
                .options
                .iter()
                .find(|o| o.label.eq_ignore_ascii_case(p))
                && !selected.contains(&opt.label)
            {
                selected.push(opt.label.clone());
            }
        }
        if !selected.is_empty() {
            return UserQuestionResponse {
                selected_options: selected,
                freeform_text: None,
                cancelled: false,
            };
        }
    }
    if !request.allow_freeform {
        return UserQuestionResponse {
            selected_options: Vec::new(),
            freeform_text: None,
            cancelled: true,
        };
    }
    UserQuestionResponse {
        selected_options: Vec::new(),
        freeform_text: Some(trimmed.to_owned()),
        cancelled: false,
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::UserQuestionOption;

    use super::*;

    #[test]
    fn parse_user_question_reply_respects_allow_freeform_and_matches_labels() {
        let req = UserQuestionRequest {
            question: "Choose DB".to_owned(),
            options: vec![
                UserQuestionOption {
                    label: "SQLite".to_owned(),
                    description: None,
                },
                UserQuestionOption {
                    label: "Postgres".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_freeform: false,
        };

        let by_num = parse_user_question_reply("2\n", &req);
        assert_eq!(by_num.selected_options, vec!["Postgres"]);
        assert!(!by_num.cancelled);

        let by_label = parse_user_question_reply("sqlite\n", &req);
        assert_eq!(by_label.selected_options, vec!["SQLite"]);
        assert!(!by_label.cancelled);

        // allow_freeform=false 时非法自由文本不得落回 freeform_text
        let invalid = parse_user_question_reply("DuckDB\n", &req);
        assert!(invalid.cancelled);
        assert!(invalid.freeform_text.is_none());
        assert_eq!(invalid.selected_options, [] as [String; 0]);
    }

    #[test]
    fn parse_approval_reply_respects_scoped_shell_decision() {
        let scoped = ApprovalDecision::ApprovePatternForSession {
            pattern: "pytest *".to_owned(),
        };
        assert_eq!(
            parse_approval_reply("s\n", Some(&scoped), false),
            ParsedApprovalReply::Choice(InteractiveChoice::Decision(scoped))
        );
        // 禁用会话放行时，`s` 绝不静默批准，而是要求用户重新确认 y/n
        assert_eq!(
            parse_approval_reply("s\n", None, false),
            ParsedApprovalReply::RetrySessionUnavailable
        );
        assert_eq!(
            parse_approval_reply("y\n", None, false),
            ParsedApprovalReply::Choice(InteractiveChoice::Decision(ApprovalDecision::ApproveOnce))
        );
    }

    #[test]
    fn parse_approval_reply_blocks_auto_edit_when_read_only() {
        assert_eq!(
            parse_approval_reply("e\n", None, false),
            ParsedApprovalReply::Choice(InteractiveChoice::SwitchToAutoEditAndApprove)
        );
        assert_eq!(
            parse_approval_reply("e\n", None, true),
            ParsedApprovalReply::RetryAutoEditBlocked
        );
        assert_eq!(
            parse_approval_reply("auto-edit\n", None, true),
            ParsedApprovalReply::RetryAutoEditBlocked
        );
        assert_eq!(
            parse_approval_reply("edit\n", None, true),
            ParsedApprovalReply::RetryAutoEditBlocked
        );
    }
}
