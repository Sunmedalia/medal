//! `/login` 凭据管理浮窗与连接探测处理。

use std::collections::{BTreeMap, BTreeSet};

use medal_provider::{ProbeResult, WireProtocol, probe_provider_connection};
use medal_tui::{ActiveOverlay, AuthProbeStatus, ProviderAuthItem, TuiEvent};

use crate::auth::{
    env_var_for_provider, normalize_provider_id, provider_endpoint_matches_official,
};
use crate::config::ResolvedConfig;
use crate::controller::SessionController;
use crate::models::CORE_PROVIDERS;
use crate::tui_bridge::{BridgeCtx, current_terminal_width};

use super::discovery::{is_saved_endpoint_bound, sync_catalog};
use super::{BackgroundResult, refresh_all_ui_snapshots, refresh_catalog_ui};

/// 返回当前生效凭据来源的脱敏单行状态描述。
pub(crate) fn format_api_key_status(cfg: &ResolvedConfig) -> String {
    cfg.api_key_source.summary()
}

#[derive(Clone)]
struct ProviderSeed {
    display_name: String,
    default_base: Option<String>,
    protocol: WireProtocol,
    is_core: bool,
}

/// 为 `/login` 浮窗组装全部已知提供商凭据概览及“新建自定义网关”入口。
pub(crate) fn build_provider_auth_items(ctrl: &SessionController) -> Vec<ProviderAuthItem> {
    let mut map: BTreeMap<String, ProviderSeed> = BTreeMap::new();
    for (id, display, base, proto) in CORE_PROVIDERS {
        map.insert(
            id.to_owned(),
            ProviderSeed {
                display_name: display.to_owned(),
                default_base: Some(base.to_owned()),
                protocol: proto,
                is_core: true,
            },
        );
    }
    for entry in ctrl.catalog.list_entries(None) {
        let pid = normalize_provider_id(&entry.provider_id);
        map.entry(pid.clone()).or_insert(ProviderSeed {
            display_name: pid,
            default_base: entry.base_url.clone(),
            protocol: entry.protocol,
            is_core: false,
        });
    }
    for pid in ctrl.auth_store.providers.keys() {
        let norm = normalize_provider_id(pid);
        map.entry(norm.clone()).or_insert(ProviderSeed {
            display_name: norm,
            default_base: None,
            protocol: WireProtocol::OpenAiChat,
            is_core: false,
        });
    }

    let active_pid = normalize_provider_id(&ctrl.cfg.catalog_entry.provider_id);
    let mut rows: Vec<(bool, bool, bool, ProviderAuthItem)> = map
        .into_iter()
        .map(|(pid, seed)| build_provider_auth_row(ctrl, &active_pid, pid, seed))
        .collect();

    rows.sort_by(|a, b| (a.0, a.1, a.2, &a.3.provider_id).cmp(&(b.0, b.1, b.2, &b.3.provider_id)));
    let mut out: Vec<ProviderAuthItem> = rows.into_iter().map(|r| r.3).collect();
    out.insert(
        0,
        ProviderAuthItem {
            provider_id: "__custom__".to_owned(),
            display_name: "Custom gateway".to_owned(),
            default_env_var: "MEDAL_API_KEY".to_owned(),
            default_base_url: None,
            protocol: WireProtocol::OpenAiChat,
            is_active: false,
            status_label: "URL + API key".to_owned(),
            has_saved_key: false,
            has_env_key: false,
            saved_base_url: None,
            is_custom_entry: true,
        },
    );
    out
}

fn build_provider_auth_row(
    ctrl: &SessionController,
    active_pid: &str,
    pid: String,
    seed: ProviderSeed,
) -> (bool, bool, bool, ProviderAuthItem) {
    let saved = ctrl.auth_store.get(&pid);
    let default_env_var = env_var_for_provider(&pid);
    let has_saved_key = saved.is_some_and(crate::auth::StoredCredential::has_secret);
    let has_env_key = std::env::var(&default_env_var).is_ok_and(|v| !v.trim().is_empty());
    let saved_base_url = saved.and_then(|c| c.base_url().map(str::to_owned));
    let protocol = saved
        .and_then(crate::auth::StoredCredential::protocol)
        .unwrap_or(seed.protocol);
    let status_label = if let Some(cred) = saved {
        let masked = cred.display_mask();
        if masked.is_empty() && cred.base_url().is_some() {
            "keyless".to_owned()
        } else {
            masked
        }
    } else if has_env_key {
        format!("env:{default_env_var}")
    } else if saved_base_url.is_some() {
        "saved gateway (no key)".to_owned()
    } else {
        String::new()
    };

    let item = ProviderAuthItem {
        is_active: pid == active_pid,
        provider_id: pid,
        display_name: seed.display_name,
        default_env_var,
        default_base_url: seed.default_base,
        protocol,
        status_label,
        has_saved_key,
        has_env_key,
        saved_base_url,
        is_custom_entry: false,
    };
    (
        !item.is_active,
        !(has_saved_key || has_env_key),
        !seed.is_core,
        item,
    )
}

pub(crate) fn open_auth_overlay(ctx: &mut BridgeCtx, focus_provider: Option<String>) {
    let width = current_terminal_width(&ctx.terminal);
    let cache = &ctx.ctrl.cfg.cache_path;
    if cache.is_absolute()
        && (ctx.ctrl.startup_issues.iter().any(|issue| {
            matches!(
                issue,
                crate::doctor::StartupIssue::CorruptedCatalogCache { .. }
            )
        }) || cache
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_none_or(|elapsed| elapsed.as_secs() >= 86400))
    {
        sync_catalog(ctx, true);
    }
    let providers = build_provider_auth_items(&ctx.ctrl);
    ctx.state.apply_tui_event(
        TuiEvent::OpenAuthOverlay {
            providers,
            focus_provider,
        },
        width,
    );
}

pub(crate) async fn handle_save_provider_auth(
    ctx: &mut BridgeCtx,
    provider_id: String,
    api_key: Option<String>,
    base_url: Option<String>,
    protocol: Option<WireProtocol>,
    default_model: Option<String>,
    is_custom: bool,
) {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.state.is_busy() || ctx.state.compacting {
        let msg = "Wait for the current task to finish before saving credentials".to_owned();
        ctx.state.apply_tui_event(
            TuiEvent::AuthOverlayUpdated {
                providers: build_provider_auth_items(&ctx.ctrl),
                probe_status: Some(AuthProbeStatus::Err(msg.clone())),
                notice: Some(msg),
            },
            width,
        );
        return;
    }
    let pid = normalize_provider_id(&provider_id);
    // 第三方目录的默认地址在保存时绑定，后续目录更新不能迁移密钥。
    let base_url = base_url.or_else(|| {
        if matches!(pid.as_str(), "openai" | "anthropic" | "deepseek") {
            return None;
        }
        let Some(ActiveOverlay::Auth(auth)) = &ctx.state.overlay else {
            return None;
        };
        let medal_tui::AuthViewMode::Configure(form) = &auth.view else {
            return None;
        };
        (!form.is_custom && form.placeholder_base_url.starts_with("http"))
            .then(|| form.placeholder_base_url.clone())
    });
    match ctx
        .ctrl
        .save_provider_auth(
            provider_id,
            api_key,
            base_url,
            protocol,
            default_model,
            is_custom,
        )
        .await
    {
        Ok(_) => {
            if let Some(ActiveOverlay::Auth(auth)) = &mut ctx.state.overlay {
                auth.view = medal_tui::AuthViewMode::ProviderList;
                auth.probe_status = AuthProbeStatus::Idle;
                auth.filter.clear();
            }
            refresh_all_ui_snapshots(ctx, Some(format!("Saved {pid}"))).await;
            let notice = if ctx.ctrl.provider_ready {
                format!(
                    "saved credentials to {} (active: {}/{})",
                    ctx.ctrl.auth_path.display(),
                    ctx.ctrl.cfg.catalog_entry.provider_id,
                    ctx.ctrl.cfg.model_id
                )
            } else {
                format!(
                    "saved credentials for '{pid}' to {} (fetching models…)",
                    ctx.ctrl.auth_path.display()
                )
            };
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: notice,
                    is_error: false,
                },
                width,
            );
            if let Some(item) = build_provider_auth_items(&ctx.ctrl)
                .into_iter()
                .find(|p| p.provider_id == pid)
                && let Some(url) = item.saved_base_url.or(item.default_base_url)
            {
                start_probe(ctx, &pid, None, url, item.protocol, true);
            }
        }
        Err(err) => {
            let err_msg = format!("failed to save credentials: {err}");
            ctx.state.apply_tui_event(
                TuiEvent::AuthOverlayUpdated {
                    providers: build_provider_auth_items(&ctx.ctrl),
                    probe_status: Some(AuthProbeStatus::Err(err_msg.clone())),
                    notice: Some(err_msg.clone()),
                },
                width,
            );
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: err_msg,
                    is_error: true,
                },
                width,
            );
        }
    }
}

pub(crate) async fn handle_remove_provider_auth(ctx: &mut BridgeCtx, provider_id: &str) {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.state.is_busy() || ctx.state.compacting {
        let msg = "Wait for the current task to finish before removing credentials".to_owned();
        ctx.state.apply_tui_event(
            TuiEvent::AuthOverlayUpdated {
                providers: build_provider_auth_items(&ctx.ctrl),
                probe_status: Some(AuthProbeStatus::Err(msg.clone())),
                notice: Some(msg.clone()),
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
        return;
    }
    ctx.probe_id = ctx.probe_id.wrapping_add(1);
    if let Some(ActiveOverlay::Auth(auth)) = &mut ctx.state.overlay {
        auth.probe_status = AuthProbeStatus::Idle;
    }
    match ctx.ctrl.remove_provider_auth(provider_id).await {
        Ok(true) => {
            let msg = format!(
                "removed saved credentials for '{}' from {}",
                normalize_provider_id(provider_id),
                ctx.ctrl.auth_path.display()
            );
            refresh_all_ui_snapshots(ctx, Some(msg.clone())).await;
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: msg,
                    is_error: false,
                },
                width,
            );
        }
        Ok(false) => {
            let msg = format!(
                "no saved credentials for '{}' in {}",
                normalize_provider_id(provider_id),
                ctx.ctrl.auth_path.display()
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
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: format!("failed to remove credentials: {err}"),
                    is_error: true,
                },
                width,
            );
        }
    }
}

pub(crate) fn handle_test_provider_connection(
    ctx: &mut BridgeCtx,
    provider_id: &str,
    api_key: Option<String>,
    base_url: String,
    protocol: WireProtocol,
) {
    start_probe(ctx, provider_id, api_key, base_url, protocol, false);
}

fn start_probe(
    ctx: &mut BridgeCtx,
    provider_id: &str,
    api_key: Option<String>,
    base_url: String,
    protocol: WireProtocol,
    open_picker: bool,
) {
    ctx.probe_id = ctx.probe_id.wrapping_add(1);
    let probe_id = ctx.probe_id;
    if let Some(ActiveOverlay::Auth(auth)) = &mut ctx.state.overlay {
        auth.probe_status = AuthProbeStatus::Probing;
    }
    let norm = normalize_provider_id(provider_id);
    let endpoint_trimmed = base_url.trim().trim_end_matches('/');
    let resolved_key = api_key
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
        .or_else(|| {
            // 仅在 saved base_url 匹配或官方直连端点匹配时使用已保存凭据（支持 Keychain 按需解析）。
            ctx.ctrl.auth_store.get(&norm).and_then(|cred| {
                let allowed = match cred.base_url() {
                    Some(u) => u.trim_end_matches('/') == endpoint_trimmed,
                    None => provider_endpoint_matches_official(&norm, Some(endpoint_trimmed)),
                };
                if !allowed {
                    return None;
                }
                cred.resolve_secret()
                    .ok()
                    .map(|k| k.trim().to_owned())
                    .filter(|k| !k.is_empty())
            })
        })
        .or_else(|| {
            // 官方环境变量同样受官方端点隔离保护，禁止外泄给第三方 Test URL。
            provider_endpoint_matches_official(&norm, Some(endpoint_trimmed))
                .then(|| env_var_for_provider(&norm))
                .and_then(|var| std::env::var(var).ok())
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        });

    let tx = ctx.bg_tx.clone();
    tokio::spawn(async move {
        let result =
            probe_provider_connection(protocol, &norm, &base_url, resolved_key.as_deref()).await;
        let _ = tx
            .send(BackgroundResult::AuthProbe {
                provider_id: norm,
                probe_id,
                open_picker,
                base_url,
                protocol,
                result,
            })
            .await;
    });
}

pub(super) async fn finish_probe(
    ctx: &mut BridgeCtx,
    provider: String,
    base_url: &str,
    protocol: WireProtocol,
    result: ProbeResult,
    open_picker: bool,
) {
    let ids: BTreeSet<_> = result
        .discovered_models
        .iter()
        .map(|m| m.model_id.clone())
        .collect();
    let status = if !result.ok {
        AuthProbeStatus::Err(result.message.clone())
    } else if ids.is_empty() {
        AuthProbeStatus::Ok("No models listed · enter a model ID manually".to_owned())
    } else {
        AuthProbeStatus::Ok(format!("{} models", ids.len()))
    };
    // 仅合并已保存的端点与协议，避免将未保存的测试地址或协议变成正式路由。
    let bound = is_saved_endpoint_bound(&ctx.ctrl, &provider, base_url, Some(protocol));
    if bound && !ids.is_empty() {
        ctx.ctrl.record_discovery(provider.clone(), result);
        refresh_catalog_ui(ctx).await;
    }
    if let Some(ActiveOverlay::Auth(auth)) = &mut ctx.state.overlay {
        let show = bound
            && open_picker
            && !ids.is_empty()
            && auth.is_probing()
            && matches!(auth.view, medal_tui::AuthViewMode::ProviderList)
            && auth.filter.is_empty();
        if auth.is_probing() {
            auth.probe_status = status;
        }
        if show {
            let mut picker = medal_tui::ModelPickerState::new(ctx.state.models.clone());
            picker.picker.title = format!("{provider} · Models");
            picker.discovered = Some((provider, ids));
            picker.refilter();
            ctx.state.overlay = Some(ActiveOverlay::ModelPicker(picker));
        }
    }
}
