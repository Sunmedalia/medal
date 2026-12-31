//! TUI 动作分发（屏幕切换、审批/提问回传、剪贴板、外部编辑器与本地 Shell 快捷执行）。

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use medal_protocol::{ApprovalDecision, PolicyMode};
use medal_tui::{TuiAction, TuiEvent};
use tokio::sync::mpsc;

use crate::commands::builtin::current_git_branch_async;
use crate::error::CliError;
use crate::input::{expand_at_mentions, run_local_shell, run_local_shell_captured};
use crate::tui_ops;

use super::session_ops::{
    fork_to_entry_live, submit_user_prompt, switch_model_live, switch_session_live,
    to_attachment_summaries,
};
use super::slash::{emit_slash_notice, handle_slash_command};
use super::{BridgeCtx, current_terminal_width, map_tui_err};

pub(crate) fn apply_screen_actions(
    actions: Vec<TuiAction>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    for action in actions {
        match action {
            TuiAction::LeaveFullscreen => {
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
            TuiAction::EnterFullscreen { .. }
            | TuiAction::LeaveFullscreen
            | TuiAction::SetMouseCapture(_) => apply_screen_actions(vec![action], ctx)?,
            TuiAction::CopyToClipboard(text) => {
                let _ = ctx.terminal.copy_to_clipboard(&text);
                let ssh_conn = std::env::var("SSH_CONNECTION").ok();
                let ssh_tty = std::env::var("SSH_TTY").ok();
                let ssh_client = std::env::var("SSH_CLIENT").ok();
                if !text.is_empty()
                    && should_attempt_os_clipboard(
                        ssh_conn.as_deref(),
                        ssh_tty.as_deref(),
                        ssh_client.as_deref(),
                    )
                    && let Some(tx) = &ctx.clipboard_tx
                {
                    let _ = tx.try_send(text);
                }
            }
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
            TuiAction::ForkToEntry {
                entry_id,
                restored_input,
            } => fork_to_entry_live(entry_id, restored_input, ctx).await?,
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
            tui_ops::open_doctor_overlay(ctx).await;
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
        TuiAction::OpenExternalEditor { initial_text } => {
            handle_open_external_editor(&initial_text, ctx).await?;
        }
        TuiAction::LoadSpillFile {
            entry_idx,
            spill_path,
            transcript_generation,
        } => {
            handle_load_spill_file(entry_idx, spill_path, transcript_generation, ctx);
        }
        _ => {}
    }
    Ok(())
}

const MAX_SPILL_READ_BYTES: usize = 2 * 1024 * 1024;

/// 受限读取当前会话 `spill_dir` 内的溢写输出文件（严格校验规范路径在目录内，最多读取 2 MiB）。
pub(crate) fn read_confined_spill_file(
    spill_dir: Option<&Path>,
    raw_path: &str,
) -> Result<String, String> {
    let Some(allowed_root) = spill_dir else {
        return Err("session spill directory is unavailable".to_owned());
    };
    let canonical_root = std::fs::canonicalize(allowed_root)
        .map_err(|err| format!("failed to resolve session spill directory: {err}"))?;
    let canonical_target = std::fs::canonicalize(raw_path)
        .map_err(|err| format!("failed to locate spill file: {err}"))?;
    if !canonical_target.starts_with(&canonical_root) || !canonical_target.is_file() {
        return Err(
            "access denied: spill path is outside the active session spill directory".to_owned(),
        );
    }

    let file = std::fs::File::open(&canonical_target)
        .map_err(|err| format!("failed to open spill file: {err}"))?;
    let metadata = file
        .metadata()
        .map_err(|err| format!("failed to inspect spill file metadata: {err}"))?;
    if !metadata.is_file() {
        return Err("access denied: spill path is not a regular file".to_owned());
    }
    let total_bytes = Some(metadata.len());
    let mut buf = Vec::new();
    let max_plus_one = u64::try_from(MAX_SPILL_READ_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    file.take(max_plus_one)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read spill file: {err}"))?;

    let truncated = buf.len() > MAX_SPILL_READ_BYTES;
    if truncated {
        buf.truncate(MAX_SPILL_READ_BYTES);
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        let total_desc = total_bytes.map_or_else(
            || format!(">{MAX_SPILL_READ_BYTES}"),
            |bytes| bytes.to_string(),
        );
        let _ = write!(
            text,
            "\n\n... [truncated spill preview at 2 MiB; total file size {total_desc} bytes — inspect with read_file/grep]"
        );
    }
    Ok(text)
}

fn handle_load_spill_file(
    entry_idx: usize,
    spill_path: String,
    transcript_generation: u64,
    ctx: &BridgeCtx,
) {
    let spill_dir = ctx.ctrl.wired.spill_dir().map(Path::to_path_buf);
    let tx = ctx.bg_tx.clone();
    tokio::spawn(async move {
        let path_for_read = spill_path.clone();
        let result = tokio::task::spawn_blocking(move || {
            read_confined_spill_file(spill_dir.as_deref(), &path_for_read)
        })
        .await
        .unwrap_or_else(|err| Err(format!("spill reader task failed: {err}")));
        let _ = tx
            .send(tui_ops::BackgroundResult::SpillFileLoaded {
                entry_idx,
                spill_path,
                transcript_generation,
                result,
            })
            .await;
    });
}

pub(super) fn parse_editor_command(raw: &str) -> Option<(String, Vec<String>)> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut in_word = false;

    for ch in raw.chars() {
        if escape {
            current.push(ch);
            escape = false;
            in_word = true;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            in_word = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            in_word = true;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            in_word = true;
            continue;
        }
        if ch.is_whitespace() {
            if in_word {
                words.push(std::mem::take(&mut current));
                in_word = false;
            }
        } else {
            current.push(ch);
            in_word = true;
        }
    }
    if in_word {
        words.push(current);
    }
    let mut iter = words.into_iter();
    let program = iter.next()?;
    Some((program, iter.collect()))
}

async fn handle_open_external_editor(
    initial_text: &str,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    let editor_raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".to_owned());
    let Some((program, editor_args)) = parse_editor_command(&editor_raw) else {
        emit_slash_notice(ctx, "invalid $VISUAL/$EDITOR command", true);
        return Ok(());
    };

    let mut tmp = tempfile::Builder::new()
        .prefix("medal-prompt-")
        .suffix(".md")
        .tempfile()?;
    tmp.write_all(initial_text.as_bytes())?;
    tmp.as_file().sync_all()?;
    let tmp_path = tmp.path().to_path_buf();
    let ws = ctx.ctrl.cfg.workspace_root.clone();

    let status_res = ctx
        .suspend_for_external(|| {
            let path = tmp_path.clone();
            async move {
                tokio::process::Command::new(&program)
                    .args(&editor_args)
                    .arg(&path)
                    .current_dir(&ws)
                    .status()
                    .await
            }
        })
        .await?;

    match status_res {
        Ok(status) if status.success() => match std::fs::read_to_string(&tmp_path) {
            Ok(edited) => {
                let normalized = edited.replace("\r\n", "\n");
                let cleaned = normalized.strip_suffix('\n').unwrap_or(&normalized);
                ctx.state.composer.set_text(cleaned);
                ctx.state.refresh_autocomplete();
                let msg = if cleaned.trim().is_empty() {
                    "Cleared composer from external editor"
                } else {
                    "Loaded draft from external editor"
                };
                emit_slash_notice(ctx, msg, false);
            }
            Err(err) => {
                emit_slash_notice(
                    ctx,
                    format!("failed to read edited draft from external editor: {err}"),
                    true,
                );
            }
        },
        Ok(status) => {
            let code = status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            emit_slash_notice(
                ctx,
                format!("external editor exited with status {code}; composer unchanged"),
                true,
            );
        }
        Err(err) => {
            emit_slash_notice(
                ctx,
                format!("failed to launch external editor '{editor_raw}': {err}"),
                true,
            );
        }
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
    if target == PolicyMode::Yolo || ctx.ctrl.policy_mode == PolicyMode::Yolo {
        if ctx.state.is_busy() || ctx.state.compacting {
            emit_slash_notice(
                ctx,
                "cannot toggle YOLO mode while a turn is running — wait or press Esc",
                true,
            );
            return Ok(());
        }
        let mut sink =
            super::TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "/mode", false);
        match ctx.ctrl.set_policy_mode_live(target, &mut sink).await {
            Ok(()) => {
                tui_ops::refresh_all_ui_snapshots(ctx, None).await;
            }
            Err(err) => {
                emit_slash_notice(ctx, err.to_string(), true);
            }
        }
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
            .suspend_for_external(|| async move { run_local_shell(&cmd_owned, &ws).await })
            .await?;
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
    let branch = current_git_branch_async(ctx.ctrl.cfg.workspace_root.clone()).await;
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

pub(super) fn spawn_os_clipboard_worker() -> (mpsc::Sender<String>, tokio::task::JoinHandle<()>) {
    let (clipboard_tx, mut clipboard_rx) = mpsc::channel::<String>(16);
    let handle = tokio::spawn(async move {
        while let Some(mut text) = clipboard_rx.recv().await {
            while let Ok(newer) = clipboard_rx.try_recv() {
                text = newer;
            }
            copy_to_os_clipboard(&text).await;
        }
    });
    (clipboard_tx, handle)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClipboardEncoding {
    Utf8,
    Utf16LeWithBom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClipboardCmd {
    pub(super) bin: String,
    pub(super) args: Vec<String>,
    pub(super) encoding: ClipboardEncoding,
}

fn non_empty_env(val: Option<&str>) -> bool {
    val.is_some_and(|s| !s.trim().is_empty())
}

pub(super) fn should_attempt_os_clipboard(
    ssh_conn: Option<&str>,
    ssh_tty: Option<&str>,
    ssh_client: Option<&str>,
) -> bool {
    !non_empty_env(ssh_conn) && !non_empty_env(ssh_tty) && !non_empty_env(ssh_client)
}

pub(super) fn clipboard_candidates_for_env(
    os: &str,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
    is_wsl: bool,
) -> Vec<ClipboardCmd> {
    let utf8 = |bin: &str, args: &[&str]| ClipboardCmd {
        bin: bin.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        encoding: ClipboardEncoding::Utf8,
    };
    match os {
        "macos" => vec![utf8("pbcopy", &[])],
        "windows" => vec![ClipboardCmd {
            bin: "clip.exe".to_owned(),
            args: Vec::new(),
            encoding: ClipboardEncoding::Utf16LeWithBom,
        }],
        _ => {
            let mut out = Vec::new();
            if non_empty_env(wayland_display) {
                out.push(utf8("wl-copy", &[]));
            }
            if non_empty_env(x11_display) {
                out.push(utf8("xclip", &["-selection", "clipboard"]));
                out.push(utf8("xsel", &["--clipboard", "--input"]));
            }
            if is_wsl {
                out.push(ClipboardCmd {
                    bin: "clip.exe".to_owned(),
                    args: Vec::new(),
                    encoding: ClipboardEncoding::Utf16LeWithBom,
                });
            }
            out
        }
    }
}

pub(super) fn encode_clipboard_payload(text: &str, encoding: &ClipboardEncoding) -> Vec<u8> {
    match encoding {
        ClipboardEncoding::Utf8 => text.as_bytes().to_vec(),
        ClipboardEncoding::Utf16LeWithBom => {
            let mut bytes = vec![0xFF, 0xFE];
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes
        }
    }
}

pub(super) async fn run_clipboard_candidates(candidates: &[ClipboardCmd], text: &str) -> bool {
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    for cmd in candidates {
        let Ok(mut child) = Command::new(&cmd.bin)
            .args(&cmd.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            continue;
        };
        let payload = encode_clipboard_payload(text, &cmd.encoding);
        let write_ok = if let Some(mut stdin) = child.stdin.take() {
            let wrote =
                tokio::time::timeout(Duration::from_secs(2), stdin.write_all(&payload)).await;
            let flushed = tokio::time::timeout(Duration::from_secs(1), stdin.shutdown()).await;
            drop(stdin);
            matches!(wrote, Ok(Ok(()))) && matches!(flushed, Ok(Ok(())))
        } else {
            false
        };
        if !write_ok {
            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
            continue;
        }
        if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(2), child.wait()).await
            && status.success()
        {
            return true;
        }
    }
    false
}

async fn copy_to_os_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let display = std::env::var("DISPLAY").ok();
    let is_wsl = std::env::var("WSL_DISTRO_NAME").is_ok_and(|v| !v.trim().is_empty())
        || std::env::var("WSL_INTEROP").is_ok_and(|v| !v.trim().is_empty());
    let candidates = clipboard_candidates_for_env(
        std::env::consts::OS,
        wayland.as_deref(),
        display.as_deref(),
        is_wsl,
    );
    let _ = run_clipboard_candidates(&candidates, text).await;
}
