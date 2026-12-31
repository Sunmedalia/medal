//! `/doctor` 诊断浮窗、自动修复与托管 Linux 沙箱安装。

use medal_tui::{DoctorCheckItem, DoctorSeverity, TuiEvent};

use crate::controller::SessionController;
use crate::doctor::{
    DiagnosticSeverity, RepairActionKind, collect_diagnostics_async, execute_local_repair,
};
use crate::error::CliError;
use crate::tui_bridge::{BridgeCtx, current_terminal_width};

use super::auth::open_auth_overlay;
use super::discovery::handle_sync_models_catalog;
use super::{BackgroundResult, refresh_all_ui_snapshots};

/// 将诊断引擎结果转换为 `/doctor` 浮窗渲染条目（在阻塞线程池异步执行，避免阻塞 TUI 循环）。
pub(crate) async fn build_doctor_items(ctrl: &SessionController) -> Vec<DoctorCheckItem> {
    collect_diagnostics_async(
        ctrl.cfg.clone(),
        ctrl.auth_path.clone(),
        ctrl.global_config_path.clone(),
        ctrl.registry.custom_command_count(),
        ctrl.startup_issues.clone(),
    )
    .await
    .into_iter()
    .map(|c| DoctorCheckItem {
        id: c.id,
        title: c.title,
        severity: match c.severity {
            DiagnosticSeverity::Ok => DoctorSeverity::Ok,
            DiagnosticSeverity::Info => DoctorSeverity::Info,
            DiagnosticSeverity::Warn => DoctorSeverity::Warn,
            DiagnosticSeverity::Error => DoctorSeverity::Error,
        },
        summary: c.summary,
        detail: c.detail,
        repair_id: c.repair.as_ref().map(RepairActionKind::stable_id),
        repair_label: c.repair.as_ref().map(RepairActionKind::button_label),
        safe_auto_fix: c.safe_auto_fix,
    })
    .collect()
}

pub(crate) async fn open_doctor_overlay(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    let checks = build_doctor_items(&ctx.ctrl).await;
    ctx.state
        .apply_tui_event(TuiEvent::OpenDoctorOverlay(checks), width);
}

pub(crate) async fn handle_doctor_repair(ctx: &mut BridgeCtx, repair_id: &str) {
    let width = current_terminal_width(&ctx.terminal);
    if let Some(pid) = repair_id.strip_prefix("configure_credentials:") {
        open_auth_overlay(ctx, Some(pid.to_owned()));
        return;
    }
    if repair_id == "sync_catalog_cache" {
        handle_sync_models_catalog(ctx);
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    "Started models.dev catalog sync in background".to_owned(),
                    false,
                )),
            },
            width,
        );
        return;
    }
    if repair_id == "install_linux_sandbox" {
        handle_install_linux_sandbox(ctx).await;
        return;
    }
    if ctx.state.is_busy() || ctx.state.compacting {
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    "Wait for the current task to finish before repairing".to_owned(),
                    true,
                )),
            },
            width,
        );
        return;
    }
    if repair_id == "trust_project_config" {
        let outcome = ctx
            .ctrl
            .reload_from_disk(Some(true))
            .await
            .map(|_| "Trusted workspace .medal.toml for this session".to_owned());
        apply_doctor_result(ctx, outcome).await;
        return;
    }
    if repair_id == "reload_memory" {
        let (count, applied_live) = ctx.ctrl.reload_memory().await;
        refresh_all_ui_snapshots(ctx, None).await;
        let skill_count = ctx.ctrl.cfg.skills.len();
        let msg = if applied_live {
            format!("Reloaded {count} memory file(s) and {skill_count} skill(s) (applied live)")
        } else {
            format!("Reloaded {count} memory file(s) and {skill_count} skill(s)")
        };
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((msg, false)),
            },
            width,
        );
        return;
    }

    let checks = collect_diagnostics_async(
        ctx.ctrl.cfg.clone(),
        ctx.ctrl.auth_path.clone(),
        ctx.ctrl.global_config_path.clone(),
        ctx.ctrl.registry.custom_command_count(),
        ctx.ctrl.startup_issues.clone(),
    )
    .await;
    let Some(repair) = checks
        .into_iter()
        .find_map(|c| c.repair.filter(|r| r.stable_id() == repair_id))
    else {
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    format!("repair '{repair_id}' is no longer applicable"),
                    true,
                )),
            },
            width,
        );
        return;
    };

    let outcome = run_local_repair_and_reload(ctx, &repair).await;
    apply_doctor_result(ctx, outcome).await;
}

pub(crate) async fn handle_doctor_repair_all(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.state.is_busy() || ctx.state.compacting {
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    "Wait for the current task to finish before running repairs".to_owned(),
                    true,
                )),
            },
            width,
        );
        return;
    }
    let checks = collect_diagnostics_async(
        ctx.ctrl.cfg.clone(),
        ctx.ctrl.auth_path.clone(),
        ctx.ctrl.global_config_path.clone(),
        ctx.ctrl.registry.custom_command_count(),
        ctx.ctrl.startup_issues.clone(),
    )
    .await;
    let mut repaired = 0usize;
    let mut first_err: Option<CliError> = None;
    for c in checks {
        if c.safe_auto_fix
            && let Some(action) = c.repair
        {
            match execute_local_repair(
                &action,
                &ctx.ctrl.cfg,
                &ctx.ctrl.global_config_path,
                &ctx.ctrl.auth_path,
            ) {
                Ok(_) => repaired += 1,
                Err(err) if first_err.is_none() => first_err = Some(err),
                Err(_) => {}
            }
        }
    }
    let _ = ctx.ctrl.reload_catalog_from_cache();
    let reload_res = ctx.ctrl.reload_from_disk(None).await;
    let summary = match (first_err, reload_res) {
        (Some(err), _) | (None, Err(err)) => Err(err),
        (None, Ok(_)) => Ok(format!("Applied {repaired} safe diagnostic repair(s)")),
    };
    apply_doctor_result(ctx, summary).await;
}

pub(crate) async fn handle_refresh_doctor(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.state.is_busy() || ctx.state.compacting {
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    "Wait for the current task to finish before refreshing".to_owned(),
                    true,
                )),
            },
            width,
        );
        return;
    }
    let _ = ctx.ctrl.reload_from_disk(None).await;
    refresh_all_ui_snapshots(ctx, None).await;
    ctx.state.apply_tui_event(
        TuiEvent::DoctorUpdated {
            checks: build_doctor_items(&ctx.ctrl).await,
            status_msg: Some(("Rechecked environment diagnostics".to_owned(), false)),
        },
        width,
    );
}

async fn run_local_repair_and_reload(
    ctx: &mut BridgeCtx,
    repair: &RepairActionKind,
) -> Result<String, CliError> {
    let summary = execute_local_repair(
        repair,
        &ctx.ctrl.cfg,
        &ctx.ctrl.global_config_path,
        &ctx.ctrl.auth_path,
    )?;
    if matches!(repair, RepairActionKind::RemoveCorruptedCache) {
        let _ = ctx.ctrl.reload_catalog_from_cache();
    }
    ctx.ctrl.reload_from_disk(None).await?;
    Ok(summary)
}

async fn apply_doctor_result(ctx: &mut BridgeCtx, res: Result<String, CliError>) {
    let width = current_terminal_width(&ctx.terminal);
    refresh_all_ui_snapshots(ctx, None).await;
    let status_msg = match res {
        Ok(msg) => Some((msg, false)),
        Err(err) => Some((err.to_string(), true)),
    };
    ctx.state.apply_tui_event(
        TuiEvent::DoctorUpdated {
            checks: build_doctor_items(&ctx.ctrl).await,
            status_msg,
        },
        width,
    );
}

async fn handle_install_linux_sandbox(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.sandbox_installing {
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    "Linux sandbox install already in progress".to_owned(),
                    false,
                )),
            },
            width,
        );
        return;
    }
    if !ctx.ctrl.cfg.medal_home.is_absolute() {
        ctx.state.apply_tui_event(
            TuiEvent::DoctorUpdated {
                checks: build_doctor_items(&ctx.ctrl).await,
                status_msg: Some((
                    "Set HOME to an absolute directory before installing medal-bwrap".to_owned(),
                    true,
                )),
            },
            width,
        );
        return;
    }

    ctx.sandbox_installing = true;
    ctx.state.apply_tui_event(
        TuiEvent::BackgroundActivity(Some("Installing medal-bwrap…".to_owned())),
        width,
    );
    ctx.state.apply_tui_event(
        TuiEvent::DoctorUpdated {
            checks: build_doctor_items(&ctx.ctrl).await,
            status_msg: Some(("Downloading medal-bwrap in background…".to_owned(), false)),
        },
        width,
    );

    let install_dir = ctx.ctrl.cfg.medal_home.join("bin");
    let repo = std::env::var("MEDAL_REPO")
        .ok()
        .filter(|r| !r.trim().is_empty())
        .unwrap_or_else(|| crate::sandbox_install::DEFAULT_RELEASE_REPO.to_owned());
    let tx = ctx.bg_tx.clone();
    tokio::spawn(async move {
        let res = crate::sandbox_install::install_hosted_bwrap(
            &crate::sandbox_install::SandboxInstallOptions {
                repo,
                version: "latest".to_owned(),
                install_dir,
                force: true,
            },
        )
        .await
        .map(|outcome| {
            format!(
                "Installed {} to {}",
                outcome.asset_name,
                outcome.installed_path.display()
            )
        })
        .map_err(|err| err.to_string());
        let _ = tx.send(BackgroundResult::SandboxInstall(res)).await;
    });
}
