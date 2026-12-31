//! `/settings` 配置编辑器快照、热更新与磁盘配置重载。

use medal_core::ThinkingMode;
use medal_tui::{SettingsSnapshot, TuiEvent};

use crate::controller::SessionController;
use crate::error::CliError;
use crate::tui_bridge::{BridgeCtx, TuiCommandSink, current_terminal_width, flush_sink_to_state};

use super::auth::format_api_key_status;
use super::refresh_all_ui_snapshots;

/// 从当前会话控制器构造 `/settings` 编辑器快照。
pub(crate) fn build_settings_snapshot(
    ctrl: &SessionController,
    show_live_thinking: bool,
    is_fullscreen: bool,
) -> SettingsSnapshot {
    let effort = match ctrl.cfg.thinking.mode {
        ThinkingMode::Disabled => "off".to_owned(),
        ThinkingMode::Adaptive { .. } => ctrl
            .cfg
            .thinking
            .effort
            .map_or_else(|| "medium".to_owned(), |e| e.as_str().to_owned()),
        ThinkingMode::Budget { .. } => "high".to_owned(),
    };
    SettingsSnapshot {
        approver: ctrl.cfg.approval.label(),
        model_id: ctrl.cfg.model_id.clone(),
        effort,
        policy_mode: ctrl.policy_mode,
        cache_ttl: ctrl.cfg.cache_ttl,
        sandbox_enabled: ctrl.cfg.sandbox_enabled,
        sandbox_locked: ctrl.cfg.security.sandbox.is_some(),
        read_only: ctrl.cfg.read_only,
        load_project_memory: ctrl.cfg.load_project_memory,
        show_live_thinking,
        max_tokens: ctrl.cfg.max_tokens,
        max_turn_steps: ctrl.cfg.max_turn_steps.unwrap_or(0),
        base_url: ctrl
            .global_cfg
            .as_ref()
            .and_then(|g| g.base_url.clone())
            .or_else(|| ctrl.cfg.base_url.clone()),
        has_project_config: ctrl.cfg.explicit_config_path.is_none()
            && ctrl.cfg.workspace_root.join(".medal.toml").is_file(),
        trust_project_config: ctrl.cfg.trust_project_config,
        fullscreen: is_fullscreen,
        mouse_scroll: ctrl.cfg.tui.mouse_scroll,
        markdown_line_numbers: ctrl.cfg.tui.markdown_line_numbers,
        theme_preset: ctrl.cfg.tui_theme.preset,
        config_path: ctrl.settings_path().display().to_string(),
        api_key_summary: format_api_key_status(&ctrl.cfg),
    }
}

pub(crate) fn open_settings_overlay(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    let snapshot = build_settings_snapshot(
        &ctx.ctrl,
        ctx.state.show_live_thinking,
        ctx.state.is_fullscreen(),
    );
    ctx.state
        .apply_tui_event(TuiEvent::OpenSettingsOverlay(snapshot), width);
}

pub(crate) async fn handle_update_setting(
    ctx: &mut BridgeCtx,
    key: String,
    value: String,
) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if key == "show_live_thinking" {
        let expanded = value.trim().eq_ignore_ascii_case("true");
        ctx.state.show_live_thinking = expanded;
        ctx.ctrl.cfg.show_live_thinking = expanded;
        ctx.ctrl.cfg.tui.show_live_thinking = expanded;
        let status_msg = if ctx.ctrl.cfg.ephemeral {
            Some((
                if expanded {
                    "Live thinking preview set to expanded (--ephemeral)".to_owned()
                } else {
                    "Live thinking preview set to collapsed (--ephemeral)".to_owned()
                },
                false,
            ))
        } else {
            match ctx.ctrl.save_show_live_thinking(expanded) {
                Ok(()) => Some((format!("Saved tui.show_live_thinking = {expanded}"), false)),
                Err(err) => Some((err.to_string(), true)),
            }
        };
        ctx.state.apply_tui_event(
            TuiEvent::SettingsUpdated {
                snapshot: build_settings_snapshot(
                    &ctx.ctrl,
                    ctx.state.show_live_thinking,
                    ctx.state.is_fullscreen(),
                ),
                status_msg,
            },
            width,
        );
        return Ok(());
    }

    if (ctx.state.is_busy() || ctx.state.compacting)
        && !matches!(
            key.as_str(),
            "theme"
                | "fullscreen"
                | "mouse_scroll"
                | "markdown_line_numbers"
                | "load_project_memory"
        )
    {
        ctx.state.apply_tui_event(
            TuiEvent::SettingsUpdated {
                snapshot: build_settings_snapshot(
                    &ctx.ctrl,
                    ctx.state.show_live_thinking,
                    ctx.state.is_fullscreen(),
                ),
                status_msg: Some((
                    "Wait for the current task to finish before applying changes".to_owned(),
                    true,
                )),
            },
            width,
        );
        return Ok(());
    }

    let mut sink = TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "settings", false);
    let res = ctx
        .ctrl
        .apply_and_save_setting(&key, &value, &mut sink)
        .await;
    let _ = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);

    match res {
        Ok(msg) => {
            sync_tui_setting_live(ctx, &key, width)?;
            refresh_all_ui_snapshots(ctx, None).await;
            ctx.state.apply_tui_event(
                TuiEvent::SettingsUpdated {
                    snapshot: build_settings_snapshot(
                        &ctx.ctrl,
                        ctx.state.show_live_thinking,
                        ctx.state.is_fullscreen(),
                    ),
                    status_msg: Some((msg, false)),
                },
                width,
            );
        }
        Err(err) => {
            ctx.state.apply_tui_event(
                TuiEvent::SettingsUpdated {
                    snapshot: build_settings_snapshot(
                        &ctx.ctrl,
                        ctx.state.show_live_thinking,
                        ctx.state.is_fullscreen(),
                    ),
                    status_msg: Some((err.to_string(), true)),
                },
                width,
            );
        }
    }
    Ok(())
}

fn sync_tui_setting_live(ctx: &mut BridgeCtx, key: &str, width: u16) -> Result<(), CliError> {
    match key {
        "theme" => {
            ctx.state.apply_tui_event(
                TuiEvent::ThemeUpdated(ctx.ctrl.cfg.tui_theme.clone()),
                width,
            );
        }
        "fullscreen" => {
            let acts = if ctx.ctrl.cfg.tui.fullscreen {
                ctx.state.enter_fullscreen()
            } else {
                ctx.state.leave_fullscreen(width)
            };
            crate::tui_bridge::apply_screen_actions(acts, ctx)?;
        }
        "mouse_scroll" => {
            let enabled = ctx.ctrl.cfg.tui.mouse_scroll;
            ctx.state
                .apply_tui_event(TuiEvent::MouseScrollUpdated(enabled), width);
            if ctx.state.is_fullscreen() {
                ctx.terminal
                    .set_mouse_capture(enabled)
                    .map_err(crate::tui_bridge::map_tui_err)?;
            }
        }
        "markdown_line_numbers" => {
            ctx.state.apply_tui_event(
                TuiEvent::MarkdownLineNumbersUpdated(ctx.ctrl.cfg.tui.markdown_line_numbers),
                width,
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn sync_tui_prefs_from_ctrl(ctx: &mut BridgeCtx, width: u16) {
    ctx.state.show_live_thinking = ctx.ctrl.cfg.show_live_thinking;
    ctx.state.apply_tui_event(
        TuiEvent::ThemeUpdated(ctx.ctrl.cfg.tui_theme.clone()),
        width,
    );
    ctx.state.apply_tui_event(
        TuiEvent::ExpandConfigUpdated(ctx.ctrl.cfg.tui_expand.clone()),
        width,
    );
    if ctx.state.status_bar != ctx.ctrl.cfg.tui.status_bar {
        ctx.state.apply_tui_event(
            TuiEvent::StatusBarConfigUpdated(Box::new(ctx.ctrl.cfg.tui.status_bar.clone())),
            width,
        );
    }
    if ctx.state.markdown_line_numbers != ctx.ctrl.cfg.tui.markdown_line_numbers {
        ctx.state.apply_tui_event(
            TuiEvent::MarkdownLineNumbersUpdated(ctx.ctrl.cfg.tui.markdown_line_numbers),
            width,
        );
    }
    if ctx.state.mouse_scroll_enabled != ctx.ctrl.cfg.tui.mouse_scroll {
        ctx.state.apply_tui_event(
            TuiEvent::MouseScrollUpdated(ctx.ctrl.cfg.tui.mouse_scroll),
            width,
        );
        if ctx.state.is_fullscreen() {
            let _ = ctx
                .terminal
                .set_mouse_capture(ctx.ctrl.cfg.tui.mouse_scroll);
        }
    }
}

pub(crate) fn handle_save_status_bar_config(
    ctx: &mut BridgeCtx,
    cfg: medal_tui::StatusBarConfig,
) -> bool {
    let width = current_terminal_width(&ctx.terminal);
    match ctx.ctrl.save_status_bar_config(cfg.clone()) {
        Ok(()) => {
            ctx.state.apply_tui_event(
                TuiEvent::StatusBarUpdated {
                    config: Box::new(cfg),
                    status_msg: Some(("Saved status bar to [tui.status_bar]".to_owned(), false)),
                },
                width,
            );
            true
        }
        Err(err) => {
            let msg = err.to_string();
            ctx.state.apply_tui_event(
                TuiEvent::StatusBarUpdated {
                    config: Box::new(ctx.ctrl.cfg.tui.status_bar.clone()),
                    status_msg: Some((msg.clone(), true)),
                },
                width,
            );
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: msg,
                    is_error: true,
                },
                width,
            );
            false
        }
    }
}

pub(crate) async fn handle_reload_config_from_disk(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.state.is_busy() || ctx.state.compacting {
        ctx.state.apply_tui_event(
            TuiEvent::SettingsUpdated {
                snapshot: build_settings_snapshot(
                    &ctx.ctrl,
                    ctx.state.show_live_thinking,
                    ctx.state.is_fullscreen(),
                ),
                status_msg: Some((
                    "Wait for the current task to finish before reloading config".to_owned(),
                    true,
                )),
            },
            width,
        );
        return;
    }
    match ctx.ctrl.reload_from_disk(None).await {
        Ok(msg) => {
            refresh_all_ui_snapshots(ctx, None).await;
            ctx.state.apply_tui_event(
                TuiEvent::SettingsUpdated {
                    snapshot: build_settings_snapshot(
                        &ctx.ctrl,
                        ctx.state.show_live_thinking,
                        ctx.state.is_fullscreen(),
                    ),
                    status_msg: Some((msg.clone(), false)),
                },
                width,
            );
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: msg,
                    is_error: false,
                },
                width,
            );
        }
        Err(err) => {
            let text = format!("reload failed: {err}");
            ctx.state.apply_tui_event(
                TuiEvent::SettingsUpdated {
                    snapshot: build_settings_snapshot(
                        &ctx.ctrl,
                        ctx.state.show_live_thinking,
                        ctx.state.is_fullscreen(),
                    ),
                    status_msg: Some((text.clone(), true)),
                },
                width,
            );
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text,
                    is_error: true,
                },
                width,
            );
        }
    }
}
