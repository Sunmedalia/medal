//! 后台模型发现与 `models.dev` 目录缓存同步。

use std::collections::BTreeMap;

use medal_provider::{WireProtocol, probe_provider_connection};
use medal_tui::TuiEvent;

use crate::auth::{normalize_provider_id, provider_endpoint_matches_official};
use crate::catalog_cache::fetch_and_cache_catalog;
use crate::config::FileConfig;
use crate::controller::SessionController;
use crate::models::{CORE_PROVIDERS, catalog_default_base_for_provider};
use crate::tui_bridge::{BridgeCtx, current_terminal_width};

use super::BackgroundResult;

pub(crate) fn handle_sync_models_catalog(ctx: &mut BridgeCtx) {
    sync_catalog(ctx, false);
    spawn_saved_provider_discoveries(ctx);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveryTarget {
    pub(crate) provider_id: String,
    pub(crate) base_url: String,
    pub(crate) protocol: WireProtocol,
    pub(crate) api_key: Option<String>,
}

fn saved_provider_discovery_target(
    ctrl: &SessionController,
    norm: &str,
    cred: &crate::auth::StoredCredential,
    trusted_proj: Option<&FileConfig>,
    glob: Option<&FileConfig>,
    active_pid: &str,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Option<DiscoveryTarget> {
    let core = CORE_PROVIDERS.iter().find(|(id, _, _, _)| *id == norm);
    let catalog_first = ctrl.catalog.list_entries(Some(norm)).into_iter().next();
    let scoped_cli = ctrl
        .cfg
        .cli_base_url
        .as_ref()
        .filter(|_| {
            crate::config::cli_base_url_applies_to_provider(
                ctrl.cfg.cli_base_url.as_deref(),
                ctrl.cfg.cli_provider.as_deref(),
                active_pid,
                norm,
                true,
            )
        })
        .cloned();
    let scoped_file = crate::config::scoped_file_base_url(
        trusted_proj,
        glob,
        norm,
        &ctrl.catalog,
        norm == active_pid,
        norm == active_pid,
    );
    let cred_base = cred
        .base_url()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let default_base = core
        .map(|(_, _, base, _)| (*base).to_owned())
        .or_else(|| catalog_first.as_ref().and_then(|e| e.base_url.clone()));
    let base_url = scoped_cli
        .or(scoped_file)
        .or_else(|| cred_base.clone())
        .or_else(|| default_base.clone())?;
    let endpoint_matches_saved = cred_base.as_deref().map_or_else(
        || {
            default_base
                .as_deref()
                .is_some_and(|d| d.trim_end_matches('/') == base_url.trim_end_matches('/'))
        },
        |url| url.trim_end_matches('/') == base_url.trim_end_matches('/'),
    );
    let protocol = if endpoint_matches_saved {
        cred.protocol()
    } else {
        None
    }
    .or_else(|| core.map(|(_, _, _, proto)| *proto))
    .or_else(|| catalog_first.map(|e| e.protocol))
    .unwrap_or(WireProtocol::OpenAiChat);
    let env_endpoint_allowed = match norm {
        "openai" | "anthropic" | "deepseek" | "google" | "gemini" => {
            provider_endpoint_matches_official(norm, Some(&base_url))
        }
        _ => default_base
            .as_deref()
            .is_some_and(|d| d.trim_end_matches('/') == base_url.trim_end_matches('/')),
    };
    let saved_blocks_env_fallback =
        endpoint_matches_saved && (cred.has_secret() || cred_base.is_some());
    let key_opt = if endpoint_matches_saved {
        cred.resolve_secret()
            .ok()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
    } else {
        None
    }
    .or_else(|| {
        if !env_endpoint_allowed || saved_blocks_env_fallback {
            return None;
        }
        let env_name = crate::auth::env_var_for_provider(norm);
        env_lookup(&env_name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    });
    let has_saved_keyless = cred_base.is_some() && !cred.has_secret() && endpoint_matches_saved;
    if key_opt.is_none()
        && (protocol == WireProtocol::AnthropicMessages
            || (!has_saved_keyless && !medal_provider::is_local_or_lan_base_url(&base_url)))
    {
        return None;
    }
    Some(DiscoveryTarget {
        provider_id: norm.to_owned(),
        base_url,
        protocol,
        api_key: key_opt,
    })
}

pub(crate) fn collect_discovery_targets_with_env(
    ctrl: &SessionController,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Vec<DiscoveryTarget> {
    let mut by_provider: BTreeMap<String, DiscoveryTarget> = BTreeMap::new();
    let trusted_proj = ctrl
        .project_cfg
        .as_ref()
        .filter(|_| ctrl.cfg.trust_project_config || ctrl.cfg.explicit_config_path.is_some());
    let glob = ctrl.global_cfg.as_ref();
    let active_pid = normalize_provider_id(&ctrl.cfg.catalog_entry.provider_id);

    for (pid, cred) in &ctrl.auth_store.providers {
        let norm = normalize_provider_id(pid);
        if norm.is_empty() {
            continue;
        }
        if let Some(target) = saved_provider_discovery_target(
            ctrl,
            &norm,
            cred,
            trusted_proj,
            glob,
            &active_pid,
            env_lookup,
        ) {
            by_provider.insert(norm, target);
        }
    }

    if let Some(ref base_url) = ctrl.cfg.base_url
        && (ctrl.cfg.api_key.is_some()
            || (ctrl.cfg.catalog_entry.protocol != WireProtocol::AnthropicMessages
                && medal_provider::is_local_or_lan_base_url(base_url)))
    {
        by_provider
            .entry(active_pid.clone())
            .or_insert_with(|| DiscoveryTarget {
                provider_id: active_pid,
                base_url: base_url.clone(),
                protocol: ctrl.cfg.catalog_entry.protocol,
                api_key: ctrl.cfg.api_key.clone(),
            });
    }

    if let Some(ref cli_base) = ctrl.cfg.cli_base_url
        && ctrl.cfg.cli_provider.is_none()
        && medal_provider::is_local_or_lan_base_url(cli_base)
    {
        by_provider
            .entry("openai".to_owned())
            .or_insert_with(|| DiscoveryTarget {
                provider_id: "openai".to_owned(),
                base_url: cli_base.clone(),
                protocol: WireProtocol::OpenAiChat,
                api_key: None,
            });
    }

    for (pid, _, default_url, proto) in CORE_PROVIDERS {
        if by_provider.contains_key(pid) {
            continue;
        }
        let scoped_url = crate::config::scoped_file_base_url(
            trusted_proj,
            glob,
            pid,
            &ctrl.catalog,
            false,
            false,
        )
        .unwrap_or_else(|| default_url.to_owned());
        let env_name = crate::auth::env_var_for_provider(pid);
        let key_opt = provider_endpoint_matches_official(pid, Some(&scoped_url))
            .then(|| {
                env_lookup(&env_name)
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
            .flatten();
        if key_opt.is_some()
            || (proto != WireProtocol::AnthropicMessages
                && medal_provider::is_local_or_lan_base_url(&scoped_url))
        {
            by_provider.insert(
                pid.to_owned(),
                DiscoveryTarget {
                    provider_id: pid.to_owned(),
                    base_url: scoped_url,
                    protocol: proto,
                    api_key: key_opt,
                },
            );
        }
    }

    by_provider.into_values().collect()
}

/// 在后台静默探测已配置/已登录提供商的远端 `/models`，以补充可切换模型清单（跳过重复并发探测）。
pub(crate) fn spawn_saved_provider_discoveries(ctx: &mut BridgeCtx) {
    if !ctx.ctrl.auth_path.is_absolute() {
        return;
    }
    let targets = collect_discovery_targets_with_env(&ctx.ctrl, &|k| std::env::var(k).ok());
    for target in targets {
        let gen_pair = ctx.ctrl.discovery_generation(&target.provider_id);
        let norm_url = target.base_url.trim_end_matches('/').to_owned();
        if ctx.discovery_inflight.get(&target.provider_id).is_some_and(
            |(inflight_gen, inflight_url, inflight_proto)| {
                *inflight_gen == gen_pair
                    && *inflight_url == norm_url
                    && *inflight_proto == target.protocol
            },
        ) {
            continue;
        }
        ctx.discovery_inflight.insert(
            target.provider_id.clone(),
            (gen_pair, norm_url, target.protocol),
        );
        let tx = ctx.bg_tx.clone();
        tokio::spawn(async move {
            let result = probe_provider_connection(
                target.protocol,
                &target.provider_id,
                &target.base_url,
                target.api_key.as_deref(),
            )
            .await;
            let _ = tx
                .send(BackgroundResult::ProviderModelsDiscovered {
                    provider_id: target.provider_id,
                    base_url: target.base_url,
                    protocol: target.protocol,
                    generation: gen_pair,
                    result,
                })
                .await;
        });
    }
}

pub(super) fn is_saved_endpoint_bound(
    ctrl: &SessionController,
    provider_id: &str,
    base_url: &str,
    protocol: Option<WireProtocol>,
) -> bool {
    ctrl.auth_store.get(provider_id).is_some_and(|cred| {
        if let Some(proto) = protocol
            && let Some(saved_proto) = cred.protocol()
            && (cred.base_url().is_some()
                || !matches!(
                    normalize_provider_id(provider_id).as_str(),
                    "anthropic" | "openai" | "deepseek"
                ))
            && saved_proto != proto
        {
            return false;
        }
        let norm = base_url.trim_end_matches('/');
        cred.base_url().map_or_else(
            || {
                provider_endpoint_matches_official(provider_id, Some(base_url))
                    || catalog_default_base_for_provider(&ctrl.catalog, provider_id)
                        .is_some_and(|def| def.trim_end_matches('/') == norm)
            },
            |url| url.trim_end_matches('/') == norm,
        )
    })
}

pub(crate) fn is_discovery_target_bound_with_env(
    ctrl: &SessionController,
    provider_id: &str,
    base_url: &str,
    protocol: WireProtocol,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> bool {
    let norm_pid = normalize_provider_id(provider_id);
    let norm_url = base_url.trim_end_matches('/');
    if collect_discovery_targets_with_env(ctrl, env_lookup)
        .into_iter()
        .any(|t| {
            t.provider_id == norm_pid
                && t.base_url.trim_end_matches('/') == norm_url
                && t.protocol == protocol
        })
    {
        return true;
    }
    is_saved_endpoint_bound(ctrl, &norm_pid, base_url, Some(protocol))
}

pub(super) fn sync_catalog(ctx: &mut BridgeCtx, quiet: bool) {
    if ctx.catalog_syncing || !ctx.ctrl.cfg.cache_path.is_absolute() {
        return;
    }
    ctx.catalog_syncing = true;
    let width = current_terminal_width(&ctx.terminal);
    if !quiet {
        ctx.state.apply_tui_event(
            TuiEvent::BackgroundActivity(Some("Syncing models.dev…".to_owned())),
            width,
        );
    }
    let cache_path = ctx.ctrl.cfg.cache_path.clone();
    let tx = ctx.bg_tx.clone();
    tokio::spawn(async move {
        let res = fetch_and_cache_catalog(&cache_path)
            .await
            .map_err(|err| err.to_string());
        let _ = tx.send(BackgroundResult::ModelsSync(res, quiet)).await;
    });
}
