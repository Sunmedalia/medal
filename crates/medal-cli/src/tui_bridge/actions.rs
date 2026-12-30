//! TUI 动作分发（屏幕切换、审批/提问回传、本地 Shell 快捷执行与后台异步任务触发）。

use medal_protocol::{ApprovalDecision, PolicyMode};
use medal_tui::{TuiAction, TuiEvent};

use crate::commands::builtin::current_git_branch;
use crate::error::CliError;
use crate::input::{expand_at_mentions, run_local_shell, run_local_shell_captured};
use crate::tui_ops;

use super::session_ops::{
    fork_to_entry_live, submit_user_prompt, switch_model_live, switch_session_live,
    to_attachment_summaries,
};
use super::slash::handle_slash_command;
use super::{BridgeCtx, current_terminal_width, map_tui_err};

pub(crate) fn apply_screen_actions(
    actions: Vec<TuiAction>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    for action in actions {
        match action {
            TuiAction::EnterAltScreen => {
                ctx.terminal.enter_alt_screen().map_err(map_tui_err)?;
            }
            TuiAction::LeaveAltScreen | TuiAction::LeaveFullscreen => {
                ctx.terminal.leave_alt_screen().map_err(map_tui_err)?;
            }
            TuiAction::EnterFullscreen { mouse_capture } => {
                ctx.terminal.enter_alt_screen().map_err(map_tui_err)?;
                ctx.terminal
                    .set_mouse_capture(mouse_capture)
                    .map_err(map_tui_err)?;
            }
            TuiAction::SetMouseCapture(enabled) => {
                ctx.terminal
                    .set_mouse_capture(enabled)
                    .map_err(map_tui_err)?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) async fn dispatch_actions(
    actions: Vec<TuiAction>,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    for action in actions {
        match action {
            TuiAction::Quit => return Ok(true),
            TuiAction::EnterAltScreen
            | TuiAction::LeaveAltScreen
            | TuiAction::EnterFullscreen { .. }
            | TuiAction::LeaveFullscreen
            | TuiAction::SetMouseCapture(_) => apply_screen_actions(vec![action], ctx)?,
            TuiAction::RedrawScreen => {
                ctx.terminal
                    .reset_screen_for_redraw()
                    .map_err(map_tui_err)?;
            }
            TuiAction::Cancel => {
                let _ = ctx.ctrl.wired.handle.cancel().await;
            }
            TuiAction::SubmitPrompt(raw) => {
                submit_user_prompt(&raw, None, None, None, None, ctx).await?;
            }
            TuiAction::Steer(raw) => {
                let expanded = expand_at_mentions(&raw, &ctx.ctrl.cfg.workspace_root);
                for warn in expanded.warnings {
                    ctx.state.apply_tui_event(
                        TuiEvent::Notice {
                            text: warn,
                            is_error: true,
                        },
                        width,
                    );
                }
                let attachments = to_attachment_summaries(&expanded.attachments);
                ctx.state.apply_tui_event(
                    TuiEvent::PromptPrepared {
                        text: raw,
                        attachments,
                    },
                    width,
                );
                ctx.ctrl.wired.handle.steer(expanded.final_prompt).await?;
            }
            TuiAction::RunLocalShell(command) => handle_local_shell(&command, ctx).await?,
            TuiAction::ExecuteSlash { name, args } => {
                if handle_slash_command(&name, &args, ctx).await? {
                    return Ok(true);
                }
            }
            TuiAction::ApprovalResponse {
                call_id,
                decision,
                switch_to_auto_edit,
            } => handle_approval_response(call_id, decision, switch_to_auto_edit, ctx).await?,
            TuiAction::AnswerUserQuestion { call_id, response } => {
                ctx.ctrl
                    .wired
                    .handle
                    .answer_user_question(call_id, response)
                    .await?;
            }
            TuiAction::SetPolicyMode(target) => request_policy_mode_async(target, ctx).await?,
            TuiAction::SwitchModel(spec) => switch_model_live(&spec, ctx).await?,
            TuiAction::SwitchSession(sid) => switch_session_live(sid, None, ctx).await?,
            TuiAction::ForkToEntry(entry_id) => fork_to_entry_live(entry_id, ctx).await?,
            other => dispatch_overlay_or_session_action(other, ctx).await?,
        }
    }
    Ok(false)
}

async fn dispatch_overlay_or_session_action(
    action: TuiAction,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    match action {
        TuiAction::SaveProviderAuth {
            provider_id,
            api_key,
            base_url,
            protocol,
            default_model,
            is_custom,
        } => {
            tui_ops::handle_save_provider_auth(
                ctx,
                provider_id,
                api_key,
                base_url,
                protocol,
                default_model,
                is_custom,
            )
            .await;
        }
        TuiAction::RemoveProviderAuth { provider_id } => {
            tui_ops::handle_remove_provider_auth(ctx, &provider_id).await;
        }
        TuiAction::TestProviderConnection {
            provider_id,
            api_key,
            base_url,
            protocol,
        } => {
            tui_ops::handle_test_provider_connection(
                ctx,
                &provider_id,
                api_key,
                base_url,
                protocol,
            );
        }
        TuiAction::UpdateSetting { key, value } => {
            tui_ops::handle_update_setting(ctx, key, value).await?;
        }
        TuiAction::ReloadConfigFromDisk => {
            tui_ops::handle_reload_config_from_disk(ctx).await;
        }
        TuiAction::RunDoctorRepair { repair_id } => {
            tui_ops::handle_doctor_repair(ctx, &repair_id).await;
        }
        TuiAction::RunDoctorRepairAll => {
            tui_ops::handle_doctor_repair_all(ctx).await;
        }
        TuiAction::RefreshDoctor => {
            tui_ops::handle_refresh_doctor(ctx).await;
        }
        TuiAction::SyncModelsCatalog => {
            tui_ops::handle_sync_models_catalog(ctx);
        }
        TuiAction::OpenAuthForProvider(focus) => {
            tui_ops::open_auth_overlay(ctx, focus);
        }
        TuiAction::OpenSettings => {
            tui_ops::open_settings_overlay(ctx);
        }
        TuiAction::OpenStatusBar => {
            let width = current_terminal_width(&ctx.terminal);
            ctx.state
                .apply_tui_event(TuiEvent::OpenStatusBarOverlay, width);
        }
        TuiAction::SaveStatusBarConfig(cfg) => {
            let _ = tui_ops::handle_save_status_bar_config(ctx, *cfg);
        }
        TuiAction::OpenDoctor => {
            tui_ops::open_doctor_overlay(ctx);
        }
        TuiAction::DeleteSession(sid) => {
            tui_ops::handle_delete_session(ctx, sid).await;
        }
        TuiAction::RenameSession { session_id, title } => {
            tui_ops::handle_rename_session(ctx, session_id, &title).await;
        }
        TuiAction::ExportSession(sid) => {
            tui_ops::handle_export_session(ctx, sid).await;
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn request_policy_mode_async(
    target: PolicyMode,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.ctrl.cfg.read_only && target != PolicyMode::Plan {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "cannot change mode under --sandbox read-only".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    ctx.ctrl.wired.handle.set_policy_mode(target).await?;
    Ok(())
}

async fn handle_local_shell(command: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if command.trim().is_empty() {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "usage: !<shell command> (for example !git status)".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    if ctx.ctrl.cfg.read_only {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "local shell disabled by --sandbox read-only".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    let ws = ctx.ctrl.cfg.workspace_root.clone();
    let cmd_owned = command.to_owned();
    let in_fullscreen = ctx.state.is_fullscreen();
    let (exit_code, notice, captured_body) = if in_fullscreen {
        match run_local_shell_captured(&cmd_owned, &ws).await {
            Ok((code, body)) => (Some(code), None, (!body.trim().is_empty()).then_some(body)),
            Err(CliError::Interrupted) => (None, Some("local shell interrupted".to_owned()), None),
            Err(err) => (None, Some(err.to_string()), None),
        }
    } else {
        let exec_res = ctx
            .terminal
            .suspend_for_external(|| async move { run_local_shell(&cmd_owned, &ws).await })
            .await
            .map_err(map_tui_err)?;
        match exec_res {
            Ok(code) => (Some(code), None, None),
            Err(CliError::Interrupted) => (None, Some("local shell interrupted".to_owned()), None),
            Err(err) => (None, Some(err.to_string()), None),
        }
    };

    let w = current_terminal_width(&ctx.terminal);
    ctx.state.apply_tui_event(
        TuiEvent::LocalShellFinished {
            command: command.to_owned(),
            exit_code,
            notice,
        },
        w,
    );
    if let Some(body) = captured_body {
        ctx.state.apply_tui_event(
            TuiEvent::CommandReport {
                title: format!("!{}", command.trim()),
                body,
                is_diff: false,
            },
            w,
        );
    }
    let branch = current_git_branch(&ctx.ctrl.cfg.workspace_root);
    ctx.state.apply_tui_event(
        TuiEvent::GitBranchUpdated(branch),
        current_terminal_width(&ctx.terminal),
    );
    Ok(())
}

async fn handle_approval_response(
    call_id: medal_protocol::ToolCallId,
    decision: ApprovalDecision,
    switch_to_auto_edit: bool,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    if switch_to_auto_edit {
        request_policy_mode_async(PolicyMode::AutoEdit, ctx).await?;
    }
    ctx.ctrl
        .wired
        .handle
        .approve_tool(call_id, decision)
        .await?;
    Ok(())
}
