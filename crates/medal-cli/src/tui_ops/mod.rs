//! TUI 交互桥接操作集：驱动 `/login`、`/settings`、`/doctor`、异步探测/同步与会话 CRUD。

mod auth;
mod discovery;
mod doctor;
mod sessions;
mod settings;
#[cfg(test)]
mod tests;

use medal_provider::{ProbeResult, WireProtocol};
use medal_tui::{ActiveOverlay, TuiEvent};

use crate::tui_bridge::{
    BridgeCtx, build_session_info, collect_slash_items, current_terminal_width,
};

pub(crate) use crate::models::{collect_model_options_with_auth, collect_provider_ids};
use auth::finish_probe;
pub(crate) use auth::{
    build_provider_auth_items, format_api_key_status, handle_remove_provider_auth,
    handle_save_provider_auth, handle_test_provider_connection, open_auth_overlay,
};
#[cfg(test)]
use discovery::collect_discovery_targets_with_env;
pub(crate) use discovery::{
    handle_sync_models_catalog, is_discovery_target_bound_with_env,
    spawn_saved_provider_discoveries,
};
pub(crate) use doctor::{
    build_doctor_items, handle_doctor_repair, handle_doctor_repair_all, handle_refresh_doctor,
    open_doctor_overlay,
};
pub(crate) use sessions::{handle_delete_session, handle_export_session, handle_rename_session};
use settings::sync_tui_prefs_from_ctrl;
pub(crate) use settings::{
    build_settings_snapshot, handle_reload_config_from_disk, handle_save_status_bar_config,
    handle_update_setting, open_settings_overlay,
};

/// 后台异步任务回传主事件循环的结果消息。
#[derive(Debug)]
pub(crate) enum BackgroundResult {
    /// 远端 `/models` 连通性与模型发现探测完成。
    AuthProbe {
        provider_id: String,
        probe_id: u64,
        open_picker: bool,
        base_url: String,
        protocol: WireProtocol,
        result: ProbeResult,
    },
    /// 启动或同步时针对已登录提供商后台静默刷新可用模型。
    ProviderModelsDiscovered {
        provider_id: String,
        base_url: String,
        protocol: WireProtocol,
        generation: (u64, u64),
        result: ProbeResult,
    },
    /// `models.dev` 目录缓存同步完成（`Ok(数量)` 或错误文本）。
    ModelsSync(Result<medal_provider::ModelCatalog, String>, bool),
    /// 后台安装托管 Linux `medal-bwrap` 沙箱完成。
    SandboxInstall(Result<String, String>),
    /// 磁盘溢写输出文件按需异步加载完成。
    SpillFileLoaded {
        entry_idx: usize,
        spill_path: String,
        transcript_generation: u64,
        result: Result<String, String>,
    },
    /// 后台外部审批器（Codex / Pi）模型目录查询完成。
    ApproverModelsLoaded {
        request_id: u64,
        source: String,
        result: Result<Vec<(String, String)>, String>,
    },
}

pub(crate) async fn refresh_catalog_ui(ctx: &mut BridgeCtx) {
    ctx.gateway_refresh_pending = ctx.state.is_busy() || ctx.state.compacting;
    if !ctx.gateway_refresh_pending
        && let Err(err) = ctx.ctrl.refresh_gateway_defaults().await
    {
        tracing::warn!(%err, "could not refresh gateway metadata");
    }
    refresh_all_ui_snapshots(ctx, None).await;
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn handle_background_result(res: BackgroundResult, ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    match res {
        BackgroundResult::AuthProbe {
            provider_id,
            probe_id,
            open_picker,
            base_url,
            protocol,
            result,
        } => {
            if probe_id != ctx.probe_id {
                return;
            }
            finish_probe(ctx, provider_id, &base_url, protocol, result, open_picker).await;
        }
        BackgroundResult::ProviderModelsDiscovered {
            provider_id,
            base_url,
            protocol,
            generation,
            result,
        } => {
            if ctx
                .discovery_inflight
                .get(&provider_id)
                .is_some_and(|(inflight_gen, _, _)| *inflight_gen == generation)
            {
                ctx.discovery_inflight.remove(&provider_id);
            }
            if generation != ctx.ctrl.discovery_generation(&provider_id) {
                return;
            }
            let bound = is_discovery_target_bound_with_env(
                &ctx.ctrl,
                &provider_id,
                &base_url,
                protocol,
                &|k| std::env::var(k).ok(),
            );
            if bound && result.ok && !result.discovered_models.is_empty() {
                ctx.ctrl.record_discovery(provider_id, result);
                refresh_catalog_ui(ctx).await;
            }
        }
        BackgroundResult::ModelsSync(sync_res, quiet) => {
            ctx.catalog_syncing = false;
            if !quiet {
                ctx.state
                    .apply_tui_event(TuiEvent::BackgroundActivity(None), width);
            }
            let (text, is_error) = match sync_res {
                Ok(overlay) => {
                    let count = overlay.len();
                    let mut catalog = medal_provider::ModelCatalog::builtin();
                    catalog.merge_overlay(overlay);
                    ctx.ctrl.replace_catalog(catalog);
                    refresh_catalog_ui(ctx).await;
                    (format!("models.dev · {count} models"), false)
                }
                Err(err) => (format!("models.dev sync failed: {err}"), true),
            };
            if !quiet {
                ctx.state
                    .apply_tui_event(TuiEvent::Notice { text, is_error }, width);
            }
        }
        BackgroundResult::SandboxInstall(install_res) => {
            ctx.sandbox_installing = false;
            ctx.state
                .apply_tui_event(TuiEvent::BackgroundActivity(None), width);
            let (text, is_error) = match install_res {
                Ok(summary) => {
                    if !ctx.state.is_busy() && !ctx.state.compacting {
                        let _ = ctx.ctrl.reload_from_disk(None).await;
                    }
                    (summary, false)
                }
                Err(err) => (format!("medal-bwrap install failed: {err}"), true),
            };
            refresh_all_ui_snapshots(ctx, None).await;
            if matches!(&ctx.state.overlay, Some(ActiveOverlay::Doctor(_))) {
                let checks = build_doctor_items(&ctx.ctrl).await;
                ctx.state.apply_tui_event(
                    TuiEvent::DoctorUpdated {
                        checks,
                        status_msg: Some((text.clone(), is_error)),
                    },
                    width,
                );
            }
            ctx.state
                .apply_tui_event(TuiEvent::Notice { text, is_error }, width);
        }
        BackgroundResult::SpillFileLoaded {
            entry_idx,
            spill_path,
            transcript_generation,
            result,
        } => {
            ctx.state.apply_tui_event(
                TuiEvent::SpillFileLoaded {
                    entry_idx,
                    spill_path,
                    transcript_generation,
                    result,
                },
                width,
            );
        }
        BackgroundResult::ApproverModelsLoaded {
            request_id,
            source,
            result,
        } => {
            crate::tui_bridge::approver::finish_models_lookup(ctx, request_id, &source, result);
        }
    }
}

pub(crate) async fn refresh_all_ui_snapshots(ctx: &mut BridgeCtx, auth_notice: Option<String>) {
    let width = current_terminal_width(&ctx.terminal);
    sync_tui_prefs_from_ctrl(ctx, width);
    ctx.state.config.sandbox_enabled = ctx.ctrl.cfg.sandbox_enabled;
    ctx.state.commands = collect_slash_items(&ctx.ctrl.registry);
    ctx.state.config.memory_count = ctx.ctrl.cfg.memory_files.len();
    ctx.state.config.builtin_command_count = ctx.ctrl.registry.builtin_command_count();
    ctx.state.config.custom_command_count = ctx.ctrl.registry.custom_command_count();
    ctx.state.config.skill_count = ctx.ctrl.cfg.skills.len();
    ctx.state.apply_tui_event(
        TuiEvent::ProviderListUpdated(collect_provider_ids(&ctx.ctrl)),
        width,
    );
    ctx.state.apply_tui_event(
        TuiEvent::ModelCatalogUpdated(collect_model_options_with_auth(&ctx.ctrl)),
        width,
    );
    if !(ctx.state.is_busy() || ctx.state.compacting)
        && let Ok(snap) = ctx.ctrl.wired.handle.status().await
    {
        let info = build_session_info(&ctx.ctrl, &snap).await;
        ctx.state
            .apply_tui_event(TuiEvent::SessionUpdated(info), width);
    }
    match &ctx.state.overlay {
        Some(ActiveOverlay::Auth(_)) => {
            ctx.state.apply_tui_event(
                TuiEvent::AuthOverlayUpdated {
                    providers: build_provider_auth_items(&ctx.ctrl),
                    probe_status: None,
                    notice: auth_notice,
                },
                width,
            );
        }
        Some(ActiveOverlay::Settings(_)) => {
            ctx.state.apply_tui_event(
                TuiEvent::SettingsUpdated {
                    snapshot: build_settings_snapshot(
                        &ctx.ctrl,
                        ctx.state.show_live_thinking,
                        ctx.state.is_fullscreen(),
                    ),
                    status_msg: auth_notice.map(|m| (m, false)),
                },
                width,
            );
        }
        Some(ActiveOverlay::Doctor(_)) => {
            let checks = build_doctor_items(&ctx.ctrl).await;
            ctx.state.apply_tui_event(
                TuiEvent::DoctorUpdated {
                    checks,
                    status_msg: auth_notice.map(|m| (m, false)),
                },
                width,
            );
        }
        _ => {}
    }
}
