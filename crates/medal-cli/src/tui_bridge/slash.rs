//! TUI 交互式斜杠命令拦截与路由（浮窗快捷菜单、模式/推理深度切换、忙碌态只读白名单）。

use medal_core::ThinkingMode;
use medal_protocol::{ContentBlock, EntryId, PolicyMode};
use medal_tui::{
    QuickSelectItem, QuickSelectOverlayState, SlashCommandItem, SlashCompleterKind,
    StatusBarConfig, StatusBarPreset, TuiAction, TuiEvent,
};

use crate::commands::{ArgCompleterKind, CommandAction, SlashCommandRegistry};
use crate::config::{parse_policy_mode, parse_thinking_spec};
use crate::error::CliError;
use crate::render::format_policy_mode;
use crate::tui_ops::{self, collect_model_options_with_auth};

use super::actions::{apply_screen_actions, dispatch_actions, request_policy_mode_async};
use super::session_ops::{
    build_session_info, flush_sink_to_state, open_session_picker, submit_user_prompt,
    sync_after_session_reset, sync_transcript_from_branch,
};
use super::{BridgeCtx, TuiCommandSink, current_terminal_width};

enum SlashIntercept {
    NotHandled,
    Handled,
    Exit,
}

pub(super) fn emit_slash_notice(ctx: &mut BridgeCtx, text: impl Into<String>, is_error: bool) {
    let width = current_terminal_width(&ctx.terminal);
    ctx.state.apply_tui_event(
        TuiEvent::Notice {
            text: text.into(),
            is_error,
        },
        width,
    );
}

#[allow(clippy::too_many_lines)]
async fn try_handle_tui_overlay_slash(
    name: &str,
    trimmed: &str,
    ctx: &mut BridgeCtx,
) -> Result<SlashIntercept, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let canon = ctx
        .ctrl
        .registry
        .lookup(name)
        .map_or_else(|| name.to_owned(), |m| m.name.clone());

    match canon.as_str() {
        "exit" => return Ok(SlashIntercept::Exit),
        "changes" if trimmed.is_empty() || trimmed.starts_with(':') => {
            super::changes::show(ctx, trimmed).await;
            return Ok(SlashIntercept::Handled);
        }
        "approver" if trimmed.is_empty() || trimmed.starts_with(':') => {
            super::approver::open(ctx, trimmed).await;
            return Ok(SlashIntercept::Handled);
        }
        "paste-image" | "paste_image" => {
            handle_paste_image_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "fullscreen" => {
            handle_fullscreen_slash(trimmed, ctx)?;
            return Ok(SlashIntercept::Handled);
        }
        "statusbar" => {
            handle_statusbar_slash(trimmed, ctx);
            return Ok(SlashIntercept::Handled);
        }
        "mode" => {
            handle_mode_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "yolo" => {
            handle_yolo_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "effort" => {
            handle_effort_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "plan"
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "off" | "exit" | "done"
                ) =>
        {
            handle_plan_toggle_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "rename" if !trimmed.is_empty() => {
            ctx.ctrl
                .wired
                .handle
                .rename_session(trimmed.to_owned())
                .await?;
            return Ok(SlashIntercept::Handled);
        }
        "permissions" if matches!(trimmed.to_ascii_lowercase().as_str(), "reset" | "clear") => {
            ctx.ctrl.wired.handle.clear_session_approvals().await?;
            return Ok(SlashIntercept::Handled);
        }
        "login" => {
            let focus = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            tui_ops::open_auth_overlay(ctx, focus);
            return Ok(SlashIntercept::Handled);
        }
        "settings" => {
            tui_ops::open_settings_overlay(ctx);
            return Ok(SlashIntercept::Handled);
        }
        "config" if trimmed.eq_ignore_ascii_case("edit") => {
            tui_ops::open_settings_overlay(ctx);
            return Ok(SlashIntercept::Handled);
        }
        "doctor" if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("fix") => {
            handle_doctor_slash(trimmed, ctx).await;
            return Ok(SlashIntercept::Handled);
        }
        "models" if trimmed.eq_ignore_ascii_case("sync") => {
            tui_ops::handle_sync_models_catalog(ctx);
            return Ok(SlashIntercept::Handled);
        }
        "model" if trimmed.is_empty() => {
            if ctx.state.is_busy() || ctx.state.compacting {
                emit_slash_notice(
                    ctx,
                    "cannot switch model while a turn is running — wait or press Esc",
                    true,
                );
            } else {
                ctx.state.apply_tui_event(TuiEvent::OpenModelPicker, width);
            }
            return Ok(SlashIntercept::Handled);
        }
        "help" if trimmed.is_empty() => {
            ctx.state.apply_tui_event(TuiEvent::OpenHelp, width);
            return Ok(SlashIntercept::Handled);
        }
        "logout" | "compact" | "sessions" | "resume" | "rewind"
            if handle_idle_only_overlay_slash(name, canon.as_str(), trimmed, ctx).await? =>
        {
            return Ok(SlashIntercept::Handled);
        }
        _ => {}
    }
    Ok(SlashIntercept::NotHandled)
}

async fn handle_paste_image_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot paste clipboard image while turn is active",
            true,
        );
        return Ok(());
    }
    let width = current_terminal_width(&ctx.terminal);
    match crate::clipboard::read_clipboard_image() {
        Ok(Some(img)) => {
            let summary = img.summary();
            let prompt_text = if trimmed.is_empty() {
                "Please inspect the attached screenshot from my clipboard.".to_owned()
            } else {
                trimmed.to_owned()
            };
            ctx.state.apply_tui_event(
                TuiEvent::PromptPrepared {
                    text: format!("[{summary}] {prompt_text}"),
                    attachments: Vec::new(),
                },
                width,
            );
            ctx.state.mark_turn_pending();
            let blocks = vec![ContentBlock::text(prompt_text), img.to_content_block()];
            if let Err(err) = ctx.ctrl.wired.handle.prompt_blocks(blocks).await {
                ctx.state.turn_pending = false;
                return Err(err.into());
            }
        }
        Ok(None) => {
            emit_slash_notice(ctx, "no PNG/JPEG image found in system clipboard", true);
        }
        Err(err) => {
            emit_slash_notice(ctx, format!("clipboard image error: {err}"), true);
        }
    }
    Ok(())
}

async fn handle_doctor_slash(trimmed: &str, ctx: &mut BridgeCtx) {
    if !trimmed.is_empty() && (ctx.state.is_busy() || ctx.state.compacting) {
        emit_slash_notice(
            ctx,
            "wait for the current task to finish before running /doctor fix",
            true,
        );
        return;
    }
    tui_ops::open_doctor_overlay(ctx).await;
    if trimmed.eq_ignore_ascii_case("fix") {
        tui_ops::handle_doctor_repair_all(ctx).await;
    }
}

async fn handle_idle_only_overlay_slash(
    name: &str,
    canon: &str,
    trimmed: &str,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let busy = ctx.state.is_busy() || ctx.state.compacting;
    let is_empty = trimmed.is_empty();
    let handles_it = matches!(canon, "logout" | "compact")
        || (matches!(canon, "sessions" | "resume" | "rewind") && is_empty);
    if !handles_it {
        return Ok(false);
    }
    if busy {
        emit_slash_notice(
            ctx,
            format!("cannot run /{name} while a turn is running — wait or press Esc"),
            true,
        );
        return Ok(true);
    }
    match canon {
        "logout" => {
            if is_empty {
                tui_ops::open_auth_overlay(ctx, None);
            } else {
                tui_ops::handle_remove_provider_auth(ctx, trimmed).await;
            }
        }
        "compact" => {
            let focus = (!is_empty).then(|| trimmed.to_owned());
            ctx.ctrl.wired.handle.compact(focus).await?;
            ctx.state
                .apply_tui_event(TuiEvent::CompactionStarted, width);
        }
        "rewind" => {
            let points = ctx.ctrl.wired.handle.rewind_points().await?;
            ctx.state
                .apply_tui_event(TuiEvent::OpenRewindPicker(points), width);
        }
        _ => open_session_picker(ctx).await?,
    }
    Ok(true)
}

pub(super) fn apply_fullscreen_slash_command(
    trimmed: &str,
    ctrl: &mut crate::controller::SessionController,
    state: &mut medal_tui::TuiState,
    width: u16,
) -> (Vec<TuiAction>, String, bool) {
    let target = match trimmed.to_ascii_lowercase().as_str() {
        "" | "toggle" => !state.is_fullscreen(),
        "on" | "true" | "1" => true,
        "off" | "false" | "0" => false,
        other => {
            return (
                Vec::new(),
                format!("unknown /fullscreen option '{other}'; expected on, off, or toggle"),
                true,
            );
        }
    };
    if target == state.is_fullscreen() {
        if !ctrl.cfg.ephemeral && ctrl.persisted_fullscreen().unwrap_or(false) != target {
            return match ctrl.save_fullscreen(target) {
                Ok(()) => (
                    Vec::new(),
                    if target {
                        "already in fullscreen workspace (saved; /fs off to return inline)"
                            .to_owned()
                    } else {
                        "already in inline scrollback mode (saved)".to_owned()
                    },
                    false,
                ),
                Err(err) => (
                    Vec::new(),
                    if target {
                        format!("already in fullscreen workspace (not saved: {err})")
                    } else {
                        format!("already in inline scrollback mode (not saved: {err})")
                    },
                    true,
                ),
            };
        }
        return (
            Vec::new(),
            if target {
                "already in fullscreen workspace (/fs off to return inline)".to_owned()
            } else {
                "already in inline scrollback mode".to_owned()
            },
            false,
        );
    }
    let acts = if target {
        state.enter_fullscreen()
    } else {
        state.leave_fullscreen(width)
    };
    let (notice, is_error) = if ctrl.cfg.ephemeral {
        let _ = ctrl.save_fullscreen(target);
        (
            if target {
                "entered fullscreen workspace (--ephemeral; /fs off to return inline)".to_owned()
            } else {
                "returned to inline scrollback mode (--ephemeral)".to_owned()
            },
            false,
        )
    } else {
        match ctrl.save_fullscreen(target) {
            Ok(()) => (
                if target {
                    "entered fullscreen workspace (saved; /fs off to return inline)".to_owned()
                } else {
                    "returned to inline scrollback mode (saved)".to_owned()
                },
                false,
            ),
            Err(err) => (
                if target {
                    format!("entered fullscreen workspace (not saved: {err})")
                } else {
                    format!("returned to inline scrollback mode (not saved: {err})")
                },
                true,
            ),
        }
    };
    (acts, notice, is_error)
}

fn handle_fullscreen_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let (acts, notice, is_error) =
        apply_fullscreen_slash_command(trimmed, &mut ctx.ctrl, &mut ctx.state, width);
    apply_screen_actions(acts, ctx)?;
    emit_slash_notice(ctx, notice, is_error);
    Ok(())
}

fn handle_statusbar_slash(trimmed: &str, ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    match trimmed.to_ascii_lowercase().as_str() {
        "" | "edit" => {
            ctx.state
                .apply_tui_event(TuiEvent::OpenStatusBarOverlay, width);
        }
        "reset" => {
            let cfg = StatusBarConfig::default();
            if tui_ops::handle_save_status_bar_config(ctx, cfg) {
                emit_slash_notice(ctx, "reset status bar to Balanced defaults", false);
            }
        }
        other => {
            if let Some(preset) = StatusBarPreset::parse(other) {
                let cfg = StatusBarConfig::from_preset(preset);
                if tui_ops::handle_save_status_bar_config(ctx, cfg) {
                    emit_slash_notice(
                        ctx,
                        format!("applied {} status bar preset", preset.label()),
                        false,
                    );
                }
            } else {
                emit_slash_notice(
                    ctx,
                    format!(
                        "unknown /statusbar option '{other}'; expected edit, balanced, rich, minimal, compact, or reset"
                    ),
                    true,
                );
            }
        }
    }
}

async fn handle_mode_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if trimmed.is_empty() {
        let ro = ctx.ctrl.cfg.read_only;
        let sbx_locked_on = ctx.ctrl.cfg.security.sandbox == Some(true);
        let has_approver = ctx.ctrl.cfg.approval.provider != "human";
        let items = [
            (
                PolicyMode::Standard,
                "standard",
                "Ask before workspace writes & shell (sandboxed)",
            ),
            (
                PolicyMode::Plan,
                "plan",
                "Strict read-only planning & research (sandboxed)",
            ),
            (
                PolicyMode::AutoEdit,
                "auto-edit",
                "Auto-approve workspace edits; ask shell (sandboxed)",
            ),
            (
                PolicyMode::BypassApprovals,
                "auto",
                "Skip Ask prompts inside OS sandbox (keep Deny)",
            ),
            (
                PolicyMode::Yolo,
                "yolo",
                "No OS sandbox & no approvals (like Codex --yolo)",
            ),
        ]
        .into_iter()
        .map(|(mode, value, desc)| {
            let locked_by_approver =
                has_approver && matches!(mode, PolicyMode::BypassApprovals | PolicyMode::Yolo);
            let locked = (ro && mode != PolicyMode::Plan)
                || (sbx_locked_on && mode == PolicyMode::Yolo)
                || locked_by_approver;
            QuickSelectItem {
                value: value.to_owned(),
                label: value.to_owned(),
                description: if locked_by_approver {
                    "Switch /approver human first".to_owned()
                } else {
                    desc.to_owned()
                },
                is_active: ctx.ctrl.policy_mode == mode,
                locked,
            }
        })
        .collect();
        ctx.state.apply_tui_event(
            TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
                "Policy Mode (/mode)",
                "mode",
                items,
            )),
            width,
        );
        return Ok(());
    }

    match parse_policy_mode(trimmed) {
        Ok(target) => {
            if target == ctx.ctrl.policy_mode {
                emit_slash_notice(
                    ctx,
                    format!("policy mode already {}", format_policy_mode(target)),
                    false,
                );
            } else if target == PolicyMode::Yolo && !ctx.ctrl.yolo_confirmed {
                open_yolo_confirm_overlay(ctx);
            } else {
                ctx.restore_guard.old_mode = None;
                request_policy_mode_async(target, ctx).await?;
            }
        }
        Err(err) => emit_slash_notice(ctx, err.to_string(), true),
    }
    Ok(())
}

fn open_yolo_confirm_overlay(ctx: &mut BridgeCtx) {
    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot toggle YOLO mode while a turn is running — wait or press Esc",
            true,
        );
        return;
    }
    if let Err(err) = ctx.ctrl.validate_can_enable_yolo() {
        emit_slash_notice(ctx, err.to_string(), true);
        return;
    }
    let width = current_terminal_width(&ctx.terminal);
    let items = vec![
        QuickSelectItem {
            value: "cancel".to_owned(),
            label: "Cancel (stay protected)".to_owned(),
            description: "Keep current mode & OS sandbox".to_owned(),
            is_active: true,
            locked: false,
        },
        QuickSelectItem {
            value: "confirm".to_owned(),
            label: "Enable YOLO Mode".to_owned(),
            description: "Disable OS sandbox & bypass all approvals (Codex --yolo)".to_owned(),
            is_active: false,
            locked: false,
        },
    ];
    ctx.state.apply_tui_event(
        TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
            "⚠ Enable YOLO Mode? (Disables OS Sandbox & Approvals)",
            "yolo",
            items,
        )),
        width,
    );
}

async fn handle_yolo_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "cancel" => {
            emit_slash_notice(ctx, "YOLO mode cancelled", false);
            return Ok(());
        }
        "status" | "show" => {
            let state = if ctx.ctrl.policy_mode == PolicyMode::Yolo {
                "ON"
            } else {
                "OFF"
            };
            let sbx = if ctx.ctrl.cfg.sandbox_enabled {
                "on"
            } else {
                "off"
            };
            emit_slash_notice(
                ctx,
                format!(
                    "YOLO mode: {state} (mode={}, OS sandbox={sbx})",
                    format_policy_mode(ctx.ctrl.policy_mode)
                ),
                false,
            );
            return Ok(());
        }
        _ => {}
    }

    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot toggle YOLO mode while a turn is running — wait or press Esc",
            true,
        );
        return Ok(());
    }

    match lower.as_str() {
        "confirm" => {
            ctx.restore_guard.old_mode = None;
            apply_yolo_transition(true, ctx).await?;
        }
        "" | "toggle" => {
            if ctx.ctrl.policy_mode == PolicyMode::Yolo {
                ctx.restore_guard.old_mode = None;
                apply_yolo_transition(false, ctx).await?;
            } else if !ctx.ctrl.yolo_confirmed {
                open_yolo_confirm_overlay(ctx);
            } else {
                ctx.restore_guard.old_mode = None;
                apply_yolo_transition(true, ctx).await?;
            }
        }
        "on" | "enable" | "true" | "1" => {
            if ctx.ctrl.policy_mode == PolicyMode::Yolo {
                emit_slash_notice(
                    ctx,
                    "YOLO mode is already active (OS sandbox disabled)",
                    false,
                );
            } else if !ctx.ctrl.yolo_confirmed {
                open_yolo_confirm_overlay(ctx);
            } else {
                ctx.restore_guard.old_mode = None;
                apply_yolo_transition(true, ctx).await?;
            }
        }
        "off" | "disable" | "false" | "0" => {
            if ctx.ctrl.policy_mode == PolicyMode::Yolo {
                ctx.restore_guard.old_mode = None;
                apply_yolo_transition(false, ctx).await?;
            } else {
                emit_slash_notice(ctx, "YOLO mode is already off", false);
            }
        }
        other => {
            emit_slash_notice(
                ctx,
                format!("unknown /yolo option '{other}'; expected on, off, or status"),
                true,
            );
        }
    }
    Ok(())
}

async fn apply_yolo_transition(enable: bool, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let mut sink = TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "/yolo", false);
    let res = if enable {
        ctx.ctrl.enable_yolo_live(&mut sink).await
    } else {
        ctx.ctrl.disable_yolo_live(&mut sink).await
    };
    let sink_actions = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
    match res {
        Ok(()) => {
            tui_ops::refresh_all_ui_snapshots(ctx, None).await;
            if !sink_actions.is_empty() {
                let _ = Box::pin(dispatch_actions(sink_actions, ctx)).await?;
            }
        }
        Err(err) => {
            emit_slash_notice(ctx, err.to_string(), true);
        }
    }
    Ok(())
}

async fn handle_effort_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if trimmed.is_empty() {
        let active_str = match ctx.ctrl.cfg.thinking.mode {
            ThinkingMode::Disabled => "off",
            ThinkingMode::Adaptive { .. } => ctx
                .ctrl
                .cfg
                .thinking
                .effort
                .map_or("medium", |e| e.as_str()),
            ThinkingMode::Budget { .. } => "high",
        };
        let items = [
            ("low", "Low thinking budget"),
            ("medium", "Balanced thinking budget"),
            ("high", "Deep reasoning budget"),
            ("xhigh", "Extra-high reasoning depth"),
            ("max", "Maximum reasoning depth"),
            ("off", "Disable extended thinking"),
        ]
        .into_iter()
        .map(|(val, desc)| QuickSelectItem {
            value: val.to_owned(),
            label: val.to_owned(),
            description: desc.to_owned(),
            is_active: active_str == val,
            locked: false,
        })
        .collect();
        ctx.state.apply_tui_event(
            TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
                "Thinking Effort (/effort)",
                "effort",
                items,
            )),
            width,
        );
        return Ok(());
    }

    match parse_thinking_spec(trimmed) {
        Ok(thinking) => {
            ctx.restore_guard.old_thinking = None;
            // ThinkingChanged 统一更新控制器和视图，避免失败时界面提前显示新设置。
            ctx.ctrl.wired.handle.set_thinking(thinking).await?;
        }
        Err(err) => emit_slash_notice(ctx, err.to_string(), true),
    }
    Ok(())
}

async fn handle_plan_toggle_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    ctx.restore_guard.old_mode = None;
    if trimmed.is_empty() {
        if ctx.ctrl.policy_mode == PolicyMode::Plan {
            let restore = ctx
                .ctrl
                .previous_non_plan_mode
                .unwrap_or(PolicyMode::Standard);
            request_policy_mode_async(restore, ctx).await?;
        } else {
            ctx.ctrl.previous_non_plan_mode = Some(ctx.ctrl.policy_mode);
            request_policy_mode_async(PolicyMode::Plan, ctx).await?;
        }
        return Ok(());
    }

    if ctx.ctrl.policy_mode == PolicyMode::Plan {
        let restore = ctx
            .ctrl
            .previous_non_plan_mode
            .unwrap_or(PolicyMode::Standard);
        request_policy_mode_async(restore, ctx).await?;
    } else {
        emit_slash_notice(ctx, "not currently in plan mode", false);
    }
    Ok(())
}

fn is_read_only_busy_safe_slash(canon: &str, trimmed: &str) -> bool {
    let sub = trimmed.split_whitespace().next().unwrap_or("");
    match canon {
        "status" | "context" | "cost" | "tools" | "todos" | "diff" | "help" => true,
        "rename" => trimmed.is_empty(),
        "doctor" => sub.eq_ignore_ascii_case("report"),
        "config" => {
            sub.is_empty() || sub.eq_ignore_ascii_case("show") || sub.eq_ignore_ascii_case("path")
        }
        "permissions" | "memory" | "bg" => sub.is_empty() || sub.eq_ignore_ascii_case("list"),
        "sandbox" => {
            sub.is_empty() || sub.eq_ignore_ascii_case("status") || sub.eq_ignore_ascii_case("show")
        }
        "skills" => {
            sub.is_empty() || sub.eq_ignore_ascii_case("list") || sub.eq_ignore_ascii_case("show")
        }
        "models" => !sub.eq_ignore_ascii_case("sync"),
        _ => false,
    }
}

pub(super) async fn handle_slash_command(
    name: &str,
    args: &str,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let trimmed = args.trim();
    match try_handle_tui_overlay_slash(name, trimmed, ctx).await? {
        SlashIntercept::Exit => return Ok(true),
        SlashIntercept::Handled => return Ok(false),
        SlashIntercept::NotHandled => {}
    }

    let canon = ctx
        .ctrl
        .registry
        .lookup(name)
        .map_or_else(|| name.to_owned(), |m| m.name.clone());
    if (ctx.state.is_busy() || ctx.state.compacting)
        && !is_read_only_busy_safe_slash(&canon, trimmed)
    {
        emit_slash_notice(
            ctx,
            format!("cannot run /{name} while a turn is running — wait or press Esc"),
            true,
        );
        return Ok(false);
    }

    let prev_gen = ctx.ctrl.session_generation;
    let prev_head = ctx.ctrl.wired.head_entry_id;
    let is_diff = name == "diff" || (canon == "changes" && trimmed.starts_with("diff "));
    let mut sink = TuiCommandSink::new(
        ctx.ctrl.cfg.catalog_entry.pricing,
        format!("/{name}"),
        is_diff,
    );
    let action_res = ctx.ctrl.execute_slash(name, args, &mut sink).await;
    let session_reset = ctx.ctrl.session_generation != prev_gen;
    if session_reset {
        sync_after_session_reset(ctx).await?;
    }
    let sink_actions = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);

    match action_res {
        Ok(CommandAction::Exit) => return Ok(true),
        Ok(CommandAction::ConfirmAndEnableYolo) => {
            open_yolo_confirm_overlay(ctx);
        }
        Ok(CommandAction::SubmitPrompt {
            prompt,
            label,
            temporary_mode,
            temporary_thinking,
            temporary_model,
        }) => {
            if !sink_actions.is_empty() && Box::pin(dispatch_actions(sink_actions, ctx)).await? {
                return Ok(true);
            }
            submit_user_prompt(
                &prompt,
                label.as_deref(),
                temporary_mode,
                temporary_thinking,
                temporary_model.as_deref(),
                ctx,
            )
            .await?;
        }
        Ok(CommandAction::Rewound { restored_input }) => {
            if let Some(text) = restored_input
                && !text.trim().is_empty()
            {
                ctx.state.composer.set_text(&text);
                ctx.state.refresh_autocomplete();
            }
            if !session_reset
                && sync_state_after_slash_continue(&canon, trimmed, prev_head, sink_actions, ctx)
                    .await?
            {
                return Ok(true);
            }
        }
        Ok(_) => {
            if !session_reset
                && sync_state_after_slash_continue(&canon, trimmed, prev_head, sink_actions, ctx)
                    .await?
            {
                return Ok(true);
            }
        }
        Err(err) => {
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: format!("command error: {err}"),
                    is_error: true,
                },
                width,
            );
            if !sink_actions.is_empty() && Box::pin(dispatch_actions(sink_actions, ctx)).await? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn sync_state_after_slash_continue(
    name: &str,
    trimmed: &str,
    prev_head: Option<EntryId>,
    sink_actions: Vec<TuiAction>,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    ctx.state.config.sandbox_enabled = ctx.ctrl.cfg.sandbox_enabled;
    if ctx.ctrl.wired.head_entry_id != prev_head {
        sync_transcript_from_branch(ctx).await?;
    }
    if matches!(name, "memory" | "skills") && trimmed.eq_ignore_ascii_case("reload") {
        ctx.state.commands = collect_slash_items(&ctx.ctrl.registry);
        ctx.state.config.memory_count = ctx.ctrl.cfg.memory_files.len();
        ctx.state.config.builtin_command_count = ctx.ctrl.registry.builtin_command_count();
        ctx.state.config.custom_command_count = ctx.ctrl.registry.custom_command_count();
        ctx.state.config.skill_count = ctx.ctrl.cfg.skills.len();
    } else if matches!(name, "model" | "models" | "config" | "logout") {
        tui_ops::refresh_all_ui_snapshots(ctx, None).await;
    } else if matches!(name, "doctor") {
        ctx.state.apply_tui_event(
            TuiEvent::ModelCatalogUpdated(collect_model_options_with_auth(&ctx.ctrl)),
            width,
        );
    } else if matches!(name, "bg" | "jobs") {
        let _ = super::sync_background_jobs_status(ctx).await;
    }
    if !(ctx.state.is_busy() || ctx.state.compacting)
        && let Ok(snap) = ctx.ctrl.wired.handle.status().await
    {
        if ctx.ctrl.wired.head_entry_id != prev_head {
            ctx.state
                .apply_tui_event(TuiEvent::TodosUpdated(snap.todos.clone()), width);
        }
        let info = build_session_info(&ctx.ctrl, &snap).await;
        ctx.state
            .apply_tui_event(TuiEvent::SessionUpdated(info), width);
    }
    Ok(!sink_actions.is_empty() && Box::pin(dispatch_actions(sink_actions, ctx)).await?)
}

pub(crate) fn collect_slash_items(registry: &SlashCommandRegistry) -> Vec<SlashCommandItem> {
    registry
        .all_commands()
        .into_iter()
        .map(|meta| SlashCommandItem {
            name: meta.name.clone(),
            aliases: meta.aliases.clone(),
            category: meta.category.title().to_owned(),
            arg_hint: meta.arg_hint.clone(),
            summary: meta.summary.clone(),
            completer: map_completer(meta.completer),
        })
        .collect()
}

const fn map_completer(kind: ArgCompleterKind) -> SlashCompleterKind {
    match kind {
        ArgCompleterKind::None => SlashCompleterKind::None,
        ArgCompleterKind::CommandName => SlashCompleterKind::CommandName,
        ArgCompleterKind::PolicyMode => SlashCompleterKind::PolicyMode,
        ArgCompleterKind::Effort => SlashCompleterKind::Effort,
        ArgCompleterKind::ModelId => SlashCompleterKind::ModelId,
        ArgCompleterKind::SessionId => SlashCompleterKind::SessionId,
        ArgCompleterKind::PlanArg => SlashCompleterKind::PlanArg,
        ArgCompleterKind::YoloArg => SlashCompleterKind::YoloArg,
        ArgCompleterKind::PermissionsAction => SlashCompleterKind::PermissionsAction,
        ArgCompleterKind::SandboxAction => SlashCompleterKind::SandboxAction,
        ArgCompleterKind::MemoryAction => SlashCompleterKind::MemoryAction,
        ArgCompleterKind::SkillAction => SlashCompleterKind::SkillAction,
        ArgCompleterKind::ReviewFlag => SlashCompleterKind::ReviewFlag,
        ArgCompleterKind::FilePath => SlashCompleterKind::FilePath,
        ArgCompleterKind::ProviderId => SlashCompleterKind::ProviderId,
        ArgCompleterKind::ModelsAction => SlashCompleterKind::ModelsAction,
        ArgCompleterKind::ConfigAction => SlashCompleterKind::ConfigAction,
        ArgCompleterKind::DoctorAction => SlashCompleterKind::DoctorAction,
        ArgCompleterKind::SessionsAction => SlashCompleterKind::SessionsAction,
        ArgCompleterKind::FullscreenArg => SlashCompleterKind::FullscreenArg,
        ArgCompleterKind::StatusBarArg => SlashCompleterKind::StatusBarArg,
    }
}
