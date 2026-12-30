//! TUI 交互桥接操作集：驱动 `/login`、`/settings`、`/doctor`、异步探测/同步与会话 CRUD。

use std::collections::BTreeMap;

use medal_core::ThinkingMode;
use medal_protocol::SessionId;
use medal_provider::{
    CatalogModelEntry, ModelCatalog, ProbeResult, WireProtocol, probe_provider_connection,
};
use medal_tui::{
    ActiveOverlay, AuthProbeStatus, DoctorCheckItem, DoctorSeverity, ModelOption, ProviderAuthItem,
    SettingsSnapshot, TuiEvent,
};

use crate::auth::{
    AuthStore, env_var_for_provider, normalize_provider_id, provider_endpoint_matches_official,
};
use crate::catalog_cache::fetch_and_cache_catalog;
use crate::config::{
    ApiKeySource, CustomModelConfig, FileConfig, ResolvedConfig, build_effective_catalog_entry,
    resolve_api_key_with_source,
};
use crate::controller::SessionController;
use crate::doctor::{
    DiagnosticSeverity, RepairActionKind, collect_diagnostics_async, execute_local_repair,
};
use crate::error::CliError;
use crate::tui_bridge::{
    BridgeCtx, TuiCommandSink, build_session_info, collect_slash_items, current_terminal_width,
    flush_sink_to_state, open_session_picker,
};

const CORE_PROVIDERS: [(&str, &str, &str, WireProtocol); 3] = [
    (
        "anthropic",
        "Anthropic",
        "https://api.anthropic.com",
        WireProtocol::AnthropicMessages,
    ),
    (
        "openai",
        "OpenAI",
        "https://api.openai.com/v1",
        WireProtocol::OpenAiResponses,
    ),
    (
        "deepseek",
        "DeepSeek",
        "https://api.deepseek.com",
        WireProtocol::OpenAiChat,
    ),
];

/// 后台异步任务回传主事件循环的结果消息。
#[derive(Debug)]
pub(crate) enum BackgroundResult {
    /// 远端 `/models` 连通性与模型发现探测完成。
    AuthProbe {
        provider_id: String,
        probe_id: u64,
        open_picker: bool,
        base_url: String,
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
}

/// 返回当前生效凭据来源的脱敏单行状态描述。
pub(crate) fn format_api_key_status(cfg: &ResolvedConfig) -> String {
    cfg.api_key_source.summary()
}

/// 收集供自动补全 `/login` / `/logout` 与筛选用的规范化提供商 ID 列表。
pub(crate) fn collect_provider_ids_from_parts(
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
) -> Vec<String> {
    let mut ids: Vec<String> = CORE_PROVIDERS
        .iter()
        .map(|(id, _, _, _)| (*id).to_owned())
        .collect();
    for entry in catalog.list_entries(None) {
        ids.push(normalize_provider_id(&entry.provider_id));
    }
    for pid in auth_store.providers.keys() {
        ids.push(normalize_provider_id(pid));
    }
    for cfg in [global_cfg, project_cfg].into_iter().flatten() {
        if let Some(p) = &cfg.provider {
            let norm = normalize_provider_id(p);
            if !norm.is_empty() {
                ids.push(norm);
            }
        }
        for custom in cfg.models.values() {
            if let Some(p) = &custom.provider {
                let norm = normalize_provider_id(p);
                if !norm.is_empty() {
                    ids.push(norm);
                }
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// 收集供自动补全 `/login` / `/logout` 与筛选用的规范化提供商 ID 列表。
pub(crate) fn collect_provider_ids(ctrl: &SessionController) -> Vec<String> {
    let trusted_proj = ctrl
        .project_cfg
        .as_ref()
        .filter(|_| ctrl.cfg.trust_project_config || ctrl.cfg.explicit_config_path.is_some());
    collect_provider_ids_from_parts(
        &ctrl.catalog,
        &ctrl.auth_store,
        ctrl.global_cfg.as_ref(),
        trusted_proj,
    )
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
        config_path: ctrl.settings_path().display().to_string(),
        api_key_summary: format_api_key_status(&ctrl.cfg),
    }
}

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

/// 收集带凭据就绪徽章与来源标签的模型目录选项（复用 `resolve_api_key_with_source` 端点隔离逻辑）。
pub(crate) fn collect_model_options_with_auth(ctrl: &SessionController) -> Vec<ModelOption> {
    collect_model_options_from_parts(
        &ctrl.cfg,
        &ctrl.catalog,
        &ctrl.auth_store,
        ctrl.global_cfg.as_ref(),
        ctrl.project_cfg.as_ref(),
    )
}

/// 基于配置快照、模型目录与凭据存储汇总可选模型列表并标注认证就绪状态。
pub(crate) fn collect_model_options_from_parts(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
) -> Vec<ModelOption> {
    collect_model_options_from_parts_with_env(
        cfg,
        catalog,
        auth_store,
        global_cfg,
        project_cfg,
        &|k| std::env::var(k).ok(),
    )
}

pub(crate) fn collect_model_options_from_parts_with_env(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Vec<ModelOption> {
    let trusted_proj =
        project_cfg.filter(|_| cfg.trust_project_config || cfg.explicit_config_path.is_some());
    let mut entries: BTreeMap<(String, String), CatalogModelEntry> = BTreeMap::new();
    for entry in catalog.list_entries(None) {
        entries.insert(
            (entry.provider_id.clone(), entry.model_id.clone()),
            (*entry).clone(),
        );
    }
    for (file_provider, model_id, custom) in global_cfg
        .into_iter()
        .flat_map(|g| {
            let fp = g.provider.as_deref();
            g.models.iter().map(move |(id, c)| (fp, id, c))
        })
        .chain(trusted_proj.into_iter().flat_map(|p| {
            let fp = p.provider.as_deref();
            p.models.iter().map(move |(id, c)| (fp, id, c))
        }))
    {
        let entry = build_effective_catalog_entry(
            catalog,
            custom.provider.as_deref().or(file_provider),
            model_id,
            Some(custom),
        );
        entries.insert((entry.provider_id.clone(), entry.model_id.clone()), entry);
    }
    entries.insert(
        (
            cfg.catalog_entry.provider_id.clone(),
            cfg.catalog_entry.model_id.clone(),
        ),
        cfg.catalog_entry.clone(),
    );

    entries
        .values()
        .map(|entry| {
            model_option_from_entry(
                catalog,
                entry,
                cfg,
                auth_store,
                global_cfg,
                trusted_proj,
                env_lookup,
            )
        })
        .collect()
}

fn catalog_default_base_for_provider(catalog: &ModelCatalog, provider_id: &str) -> Option<String> {
    let norm = normalize_provider_id(provider_id);
    if let Some((_, _, base, _)) = CORE_PROVIDERS.iter().find(|(id, _, _, _)| *id == norm) {
        return Some((*base).to_owned());
    }
    catalog
        .list_entries(Some(&norm))
        .into_iter()
        .find_map(|entry| entry.base_url.clone())
}

fn lookup_scoped_custom_model<'a>(
    catalog: &ModelCatalog,
    entry: &CatalogModelEntry,
    proj: Option<&'a FileConfig>,
    glob: Option<&'a FileConfig>,
) -> Option<&'a CustomModelConfig> {
    proj.and_then(|p| {
        p.models.get(&entry.model_id).filter(|model| {
            crate::config::custom_matches_provider_scope(
                catalog,
                p.provider.as_deref(),
                &entry.model_id,
                model,
                Some(&entry.provider_id),
            )
        })
    })
    .or_else(|| {
        glob.and_then(|g| {
            g.models.get(&entry.model_id).filter(|model| {
                crate::config::custom_matches_provider_scope(
                    catalog,
                    g.provider.as_deref(),
                    &entry.model_id,
                    model,
                    Some(&entry.provider_id),
                )
            })
        })
    })
}

#[derive(Clone, Copy)]
struct ModelOptionScope<'a> {
    catalog: &'a ModelCatalog,
    cfg: &'a ResolvedConfig,
    auth_store: &'a AuthStore,
    glob: Option<&'a FileConfig>,
    proj: Option<&'a FileConfig>,
}

fn evaluate_entry_endpoint_and_source(
    scope: ModelOptionScope<'_>,
    entry: &CatalogModelEntry,
    custom: Option<&CustomModelConfig>,
    env_name: Option<&str>,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (CatalogModelEntry, ApiKeySource) {
    let mut effective = entry.clone();
    if entry.model_id == scope.cfg.catalog_entry.model_id
        && entry.provider_id == scope.cfg.catalog_entry.provider_id
    {
        return (effective, scope.cfg.api_key_source.clone());
    }
    let saved_cred = scope.auth_store.get(&entry.provider_id);
    let active_pid = scope.cfg.catalog_entry.provider_id.as_str();
    let allow_unscoped = entry.provider_id == active_pid;
    let catalog_default_base = entry.base_url.clone();
    let saved_base = saved_cred.and_then(|c| c.base_url().map(str::to_owned));
    let scoped_cli_base = scope
        .cfg
        .cli_base_url
        .as_ref()
        .filter(|_| {
            crate::config::cli_base_url_applies_to_provider(
                scope.cfg.cli_base_url.as_deref(),
                scope.cfg.cli_provider.as_deref(),
                active_pid,
                &entry.provider_id,
                saved_cred.is_some(),
            )
        })
        .cloned();
    let scoped_file_base = crate::config::scoped_file_base_url(
        scope.proj,
        scope.glob,
        &entry.provider_id,
        scope.catalog,
        allow_unscoped,
        allow_unscoped,
    );
    effective.base_url = scoped_cli_base
        .or(scoped_file_base)
        .or_else(|| custom.and_then(|c| c.base_url.clone()))
        .or(saved_base.clone())
        .or_else(|| catalog_default_base.clone());

    let endpoint_matches_saved = saved_cred.is_some_and(|cred| {
        cred.base_url().map_or_else(
            || {
                effective
                    .base_url
                    .as_deref()
                    .map(|u| u.trim_end_matches('/'))
                    == catalog_default_base
                        .as_deref()
                        .map(|u| u.trim_end_matches('/'))
            },
            |url| {
                effective
                    .base_url
                    .as_deref()
                    .map(|u| u.trim_end_matches('/'))
                    == Some(url.trim_end_matches('/'))
            },
        )
    });
    if custom.and_then(|c| c.protocol).is_none()
        && endpoint_matches_saved
        && let Some(saved_proto) = saved_cred.and_then(crate::auth::StoredCredential::protocol)
        && (saved_base.is_some()
            || !matches!(
                effective.provider_id.as_str(),
                "anthropic" | "openai" | "deepseek"
            ))
    {
        effective.protocol = saved_proto;
    }
    let (_, src) = resolve_api_key_with_source(
        env_name,
        &effective,
        catalog_default_base.as_deref(),
        scope.auth_store,
        env_lookup,
    );
    (effective, src)
}

fn summarize_model_auth_status(
    effective: &CatalogModelEntry,
    source: ApiKeySource,
    saved_cred: Option<&crate::auth::StoredCredential>,
    active_pid: &str,
    has_custom: bool,
    env_name: Option<&str>,
) -> (bool, Option<String>) {
    let (ready, tag) = match source {
        ApiKeySource::AuthFile { .. } => (true, Some("auth.json".to_owned())),
        ApiKeySource::EnvVar { var_name, .. } => {
            if var_name == "MEDAL_API_KEY" && env_name != Some("MEDAL_API_KEY") {
                let ready = effective.provider_id == active_pid || has_custom;
                let label = if ready {
                    format!("env:{var_name}")
                } else {
                    "no key".to_owned()
                };
                (ready, Some(label))
            } else {
                (true, Some(format!("env:{var_name}")))
            }
        }
        ApiKeySource::KeylessLocalGateway => {
            let saved_keyless = saved_cred.is_some_and(|c| {
                !c.has_secret()
                    && c.base_url().is_some()
                    && effective
                        .base_url
                        .as_deref()
                        .map(|u| u.trim_end_matches('/'))
                        == c.base_url().map(|u| u.trim_end_matches('/'))
            });
            let local_or_lan = effective.protocol == WireProtocol::OllamaNative
                || effective
                    .base_url
                    .as_deref()
                    .is_some_and(medal_provider::is_local_or_lan_base_url);
            let ready = saved_keyless || local_or_lan;
            (
                ready,
                Some(if ready {
                    "local gateway".to_owned()
                } else {
                    "no key".to_owned()
                }),
            )
        }
        ApiKeySource::Missing => (false, Some("no key".to_owned())),
    };
    let requires_explicit_base = !matches!(
        effective.provider_id.as_str(),
        "anthropic"
            | "openai"
            | "deepseek"
            | "google"
            | "gemini"
            | "ollama"
            | "amazon-bedrock"
            | "bedrock"
    );
    if ready && requires_explicit_base && effective.base_url.is_none() {
        (false, Some("no base_url".to_owned()))
    } else {
        (ready, tag)
    }
}

fn model_option_from_entry(
    catalog: &ModelCatalog,
    entry: &CatalogModelEntry,
    cfg: &ResolvedConfig,
    auth_store: &AuthStore,
    glob: Option<&FileConfig>,
    proj: Option<&FileConfig>,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> ModelOption {
    let custom = lookup_scoped_custom_model(catalog, entry, proj, glob);
    let saved_cred = auth_store.get(&entry.provider_id);
    let active_pid = cfg.catalog_entry.provider_id.as_str();
    let allow_unscoped = entry.provider_id == active_pid;
    let env_name = crate::config::scoped_api_key_env(
        proj,
        glob,
        custom,
        &entry.provider_id,
        catalog,
        allow_unscoped,
        allow_unscoped,
    );
    let (effective, source) = evaluate_entry_endpoint_and_source(
        ModelOptionScope {
            catalog,
            cfg,
            auth_store,
            glob,
            proj,
        },
        entry,
        custom,
        env_name.as_deref(),
        env_lookup,
    );
    let (auth_ready, auth_tag) = summarize_model_auth_status(
        &effective,
        source,
        saved_cred,
        active_pid,
        custom.is_some(),
        env_name.as_deref(),
    );

    ModelOption {
        provider_id: entry.provider_id.clone(),
        model_id: entry.model_id.clone(),
        display_name: entry.display_name.clone(),
        protocol: effective.protocol,
        context_window: entry.capabilities.context_window,
        max_output_tokens: entry.capabilities.max_output_tokens,
        supports_thinking: entry.capabilities.supports_thinking,
        input_per_mtok: entry.pricing.map(|p| p.input_per_mtok),
        output_per_mtok: entry.pricing.map(|p| p.output_per_mtok),
        auth_ready,
        auth_tag,
    }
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

pub(crate) async fn open_doctor_overlay(ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    let checks = build_doctor_items(&ctx.ctrl).await;
    ctx.state
        .apply_tui_event(TuiEvent::OpenDoctorOverlay(checks), width);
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
                result,
            })
            .await;
    });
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
            "fullscreen" | "mouse_scroll" | "markdown_line_numbers" | "load_project_memory"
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

fn sync_tui_prefs_from_ctrl(ctx: &mut BridgeCtx, width: u16) {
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
        let msg = if applied_live {
            format!("Reloaded {count} memory file(s) (applied live)")
        } else {
            format!("Reloaded {count} memory file(s)")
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
    let key_opt = if endpoint_matches_saved {
        cred.resolve_secret()
            .ok()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
    } else {
        None
    }
    .or_else(|| {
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
        let key_opt = env_lookup("OPENAI_API_KEY")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        by_provider
            .entry("openai".to_owned())
            .or_insert_with(|| DiscoveryTarget {
                provider_id: "openai".to_owned(),
                base_url: cli_base.clone(),
                protocol: WireProtocol::OpenAiChat,
                api_key: key_opt,
            });
    }

    for (pid, _, default_url, proto) in CORE_PROVIDERS {
        if by_provider.contains_key(pid) {
            continue;
        }
        let env_name = crate::auth::env_var_for_provider(pid);
        let key_opt = env_lookup(&env_name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let scoped_url = crate::config::scoped_file_base_url(
            trusted_proj,
            glob,
            pid,
            &ctrl.catalog,
            false,
            false,
        )
        .unwrap_or_else(|| default_url.to_owned());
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

fn is_saved_endpoint_bound(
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

fn sync_catalog(ctx: &mut BridgeCtx, quiet: bool) {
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

async fn finish_probe(
    ctx: &mut BridgeCtx,
    provider: String,
    base_url: &str,
    result: ProbeResult,
    open_picker: bool,
) {
    let ids: std::collections::BTreeSet<_> = result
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
    // 仅合并已保存的端点，避免将未保存的测试地址变成正式路由。
    let bound = is_saved_endpoint_bound(&ctx.ctrl, &provider, base_url, None);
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
            result,
        } => {
            if probe_id != ctx.probe_id {
                return;
            }
            finish_probe(ctx, provider_id, &base_url, result, open_picker).await;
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
    }
}

pub(crate) async fn handle_delete_session(ctx: &mut BridgeCtx, sid: SessionId) {
    let feedback = match ctx.ctrl.delete_saved_session(sid) {
        Ok(()) => {
            let full = sid.to_string();
            (
                format!("Deleted session {}", &full[..full.len().min(8)]),
                false,
            )
        }
        Err(err) => (err.to_string(), true),
    };
    refresh_session_picker_with_status(ctx, feedback).await;
}

pub(crate) async fn handle_rename_session(ctx: &mut BridgeCtx, sid: SessionId, title: &str) {
    let feedback = match ctx.ctrl.rename_any_session(sid, title).await {
        Ok(()) => {
            if sid == ctx.ctrl.wired.session_id
                && let Ok(snap) = ctx.ctrl.wired.handle.snapshot().await
            {
                let width = current_terminal_width(&ctx.terminal);
                let info = build_session_info(&ctx.ctrl, &snap).await;
                ctx.state
                    .apply_tui_event(TuiEvent::SessionUpdated(info), width);
            }
            (format!("Renamed session to '{title}'"), false)
        }
        Err(err) => (err.to_string(), true),
    };
    refresh_session_picker_with_status(ctx, feedback).await;
}

pub(crate) async fn handle_export_session(ctx: &mut BridgeCtx, sid: SessionId) {
    let feedback = match ctx.ctrl.export_any_session(sid).await {
        Ok(path) => (format!("Exported to {}", path.display()), false),
        Err(err) => (err.to_string(), true),
    };
    refresh_session_picker_with_status(ctx, feedback).await;
}

async fn refresh_session_picker_with_status(ctx: &mut BridgeCtx, feedback: (String, bool)) {
    let show_all = matches!(
        &ctx.state.overlay,
        Some(ActiveOverlay::SessionPicker(sp)) if sp.picker.show_all
    );
    let _ = open_session_picker(ctx).await;
    if let Some(ActiveOverlay::SessionPicker(sp)) = &mut ctx.state.overlay {
        sp.picker.show_all = show_all;
        sp.refilter();
        sp.status_msg = Some(feedback);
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
    ctx.state.apply_tui_event(
        TuiEvent::ProviderListUpdated(collect_provider_ids(&ctx.ctrl)),
        width,
    );
    ctx.state.apply_tui_event(
        TuiEvent::ModelCatalogUpdated(collect_model_options_with_auth(&ctx.ctrl)),
        width,
    );
    if !(ctx.state.is_busy() || ctx.state.compacting)
        && let Ok(snap) = ctx.ctrl.wired.handle.snapshot().await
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

#[cfg(test)]
mod tests {
    use clap::Parser;
    use medal_core::ProviderCapabilities;
    use medal_provider::ModelCatalog;

    use super::*;
    use crate::auth::{AuthStore, StoredCredential};
    use crate::cli::Cli;
    use crate::config::{CustomModelConfig, FileConfig, resolve_config_with_auth};

    #[test]
    fn collect_model_options_only_marks_authenticated_or_configured_models_ready() {
        let cli = Cli::parse_from(["medal", "--no-sandbox", "--trust-project-config"]);
        let mut auth = AuthStore::new();
        auth.insert(
            "openai",
            StoredCredential::ApiKey {
                key: "sk-openai-123".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        auth.insert(
            "my-gw",
            StoredCredential::ApiKey {
                key: String::new(),
                base_url: Some("http://127.0.0.1:11434/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );

        let mut glob = FileConfig::default();
        glob.models.insert(
            "qwen3-local".to_owned(),
            CustomModelConfig {
                provider: Some("my-gw".to_owned()),
                ..Default::default()
            },
        );

        let catalog = ModelCatalog::builtin();
        let cfg = resolve_config_with_auth(
            &cli,
            Some(glob.clone()),
            None,
            &catalog,
            false,
            &auth,
            |_| None,
        )
        .unwrap();

        let opts = collect_model_options_from_parts_with_env(
            &cfg,
            &catalog,
            &auth,
            Some(&glob),
            None,
            &|_| None,
        );
        let ready: Vec<(&str, &str)> = opts
            .iter()
            .filter(|m| m.auth_ready)
            .map(|m| (m.provider_id.as_str(), m.model_id.as_str()))
            .collect();
        assert!(ready.contains(&("openai", "gpt-6.3-astra")), "{ready:?}");
        assert!(ready.contains(&("my-gw", "qwen3-local")), "{ready:?}");
        assert!(
            !ready.contains(&("anthropic", "claude-sonnet-5-6")),
            "{ready:?}"
        );
        assert!(
            !ready.contains(&("deepseek", "deepseek-flash")),
            "{ready:?}"
        );

        // 通用 MEDAL_API_KEY 或全局 base_url 不得把无关目录提供商错误标为 auth_ready
        let fallback_cli = Cli::parse_from(["medal", "--no-sandbox"]);
        let fallback_cfg = resolve_config_with_auth(
            &fallback_cli,
            None,
            None,
            &catalog,
            false,
            &AuthStore::new(),
            |k| (k == "MEDAL_API_KEY").then(|| "sk-generic".to_owned()),
        )
        .unwrap();
        let fallback_opts = collect_model_options_from_parts_with_env(
            &fallback_cfg,
            &catalog,
            &AuthStore::new(),
            None,
            None,
            &|k| (k == "MEDAL_API_KEY").then(|| "sk-generic".to_owned()),
        );
        let fallback_ready: Vec<(&str, &str)> = fallback_opts
            .iter()
            .filter(|m| m.auth_ready)
            .map(|m| (m.provider_id.as_str(), m.model_id.as_str()))
            .collect();
        assert!(
            fallback_ready.iter().all(|(p, _)| *p == "anthropic"),
            "{fallback_ready:?}"
        );
    }

    fn test_catalog_entry(
        provider_id: &str,
        model_id: &str,
        protocol: WireProtocol,
        base_url: &str,
        env_var: &str,
    ) -> CatalogModelEntry {
        CatalogModelEntry {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            display_name: model_id.to_owned(),
            protocol,
            base_url: Some(base_url.to_owned()),
            env_vars: vec![env_var.to_owned()],
            capabilities: ProviderCapabilities::default(),
            preserve_reasoning_content: false,
            supports_temperature: true,
            pricing: None,
            max_compaction_trigger_tokens: None,
        }
    }

    #[test]
    fn collect_model_options_scopes_env_custom_models_base_url_and_protocol() {
        let mut catalog = ModelCatalog::builtin();
        catalog.insert(test_catalog_entry(
            "openrouter",
            "gpt-6.3-astra",
            WireProtocol::OpenAiChat,
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
        ));

        let cli = Cli::parse_from(["medal", "--no-sandbox", "--trust-project-config"]);
        let mut glob = FileConfig {
            provider: Some("openai".to_owned()),
            model: Some("gpt-6.3-astra".to_owned()),
            api_key_env: Some("MY_OAI_KEY".to_owned()),
            ..FileConfig::default()
        };
        glob.models.insert(
            "gpt-6.3-astra".to_owned(),
            CustomModelConfig {
                provider: None,
                api_key_env: Some("ASTRA_SPECIAL".to_owned()),
                ..Default::default()
            },
        );
        glob.models.insert(
            "qwen3".to_owned(),
            CustomModelConfig {
                provider: Some("gw-a".to_owned()),
                base_url: Some("http://127.0.0.1:8001/v1".to_owned()),
                ..Default::default()
            },
        );
        glob.models.insert(
            "pub-no-key".to_owned(),
            CustomModelConfig {
                provider: Some("pub-gw".to_owned()),
                base_url: Some("https://public.example/v1".to_owned()),
                ..Default::default()
            },
        );
        glob.models.insert(
            "no-base".to_owned(),
            CustomModelConfig {
                provider: Some("no-base-gw".to_owned()),
                api_key_env: Some("MY_OAI_KEY".to_owned()),
                ..Default::default()
            },
        );
        let mut proj = FileConfig::default();
        proj.models.insert(
            "qwen3".to_owned(),
            CustomModelConfig {
                provider: Some("gw-b".to_owned()),
                base_url: Some("http://127.0.0.1:8002/v1".to_owned()),
                ..Default::default()
            },
        );

        let mut auth = AuthStore::new();
        auth.insert(
            "openrouter",
            StoredCredential::ApiKey {
                key: String::new(),
                base_url: Some("https://gateway.invalid/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiResponses),
            },
        );

        let lookup = |k: &str| match k {
            "MY_OAI_KEY" => Some("sk-oai".to_owned()),
            "ASTRA_SPECIAL" => Some("sk-special".to_owned()),
            _ => None,
        };
        let cfg = resolve_config_with_auth(
            &cli,
            Some(glob.clone()),
            Some(proj.clone()),
            &catalog,
            false,
            &auth,
            lookup,
        )
        .unwrap();
        let opts = collect_model_options_from_parts_with_env(
            &cfg,
            &catalog,
            &auth,
            Some(&glob),
            Some(&proj),
            &lookup,
        );

        let find = |p: &str, m: &str| opts.iter().find(|o| o.provider_id == p && o.model_id == m);
        let oai = find("openai", "gpt-6.3-astra").unwrap();
        assert!(oai.auth_ready);
        assert_eq!(oai.auth_tag.as_deref(), Some("env:ASTRA_SPECIAL"));

        let or_opt = find("openrouter", "gpt-6.3-astra").unwrap();
        assert!(or_opt.auth_ready);
        assert_eq!(or_opt.protocol, WireProtocol::OpenAiResponses);

        assert!(find("gw-a", "qwen3").unwrap().auth_ready);
        assert!(find("gw-b", "qwen3").unwrap().auth_ready);
        assert!(!find("pub-gw", "pub-no-key").unwrap().auth_ready);
        assert!(!find("no-base-gw", "no-base").unwrap().auth_ready);
        assert!(!find("deepseek", "deepseek-flash").unwrap().auth_ready);
    }

    #[test]
    fn collect_model_options_handles_unscoped_local_cli_base_url_without_provider() {
        let catalog = ModelCatalog::builtin();
        let local_cli = Cli::parse_from([
            "medal",
            "--no-sandbox",
            "--base-url",
            "http://127.0.0.1:11434/v1",
        ]);
        let local_cfg = resolve_config_with_auth(
            &local_cli,
            None,
            None,
            &catalog,
            false,
            &AuthStore::new(),
            |_| None,
        )
        .unwrap();
        let local_opts = collect_model_options_from_parts_with_env(
            &local_cfg,
            &catalog,
            &AuthStore::new(),
            None,
            None,
            &|_| None,
        );
        assert!(
            local_opts
                .iter()
                .find(|o| o.provider_id == "openai" && o.model_id == "gpt-6.3-astra")
                .unwrap()
                .auth_ready
        );
        assert!(
            !local_opts
                .iter()
                .find(|o| o.provider_id == "anthropic" && o.model_id == "claude-sonnet-5-6")
                .unwrap()
                .auth_ready
        );
    }

    #[tokio::test]
    async fn discovery_targets_cover_env_keyless_and_catalog_defaults_with_protocol_guard() {
        let mut catalog = ModelCatalog::builtin();
        catalog.insert(test_catalog_entry(
            "openrouter",
            "qwen3",
            WireProtocol::OpenAiChat,
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
        ));
        let mut auth = AuthStore::new();
        auth.insert(
            "openrouter",
            StoredCredential::ApiKey {
                key: "sk-or-1".to_owned(),
                base_url: None,
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );
        auth.insert(
            "gw",
            StoredCredential::ApiKey {
                key: String::new(),
                base_url: Some("https://gateway.invalid/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiResponses),
            },
        );
        let cli = Cli::parse_from([
            "medal",
            "--no-sandbox",
            "--ephemeral",
            "--provider",
            "openai",
            "--base-url",
            "http://127.0.0.1:11434/v1",
        ]);
        let cfg =
            resolve_config_with_auth(&cli, None, None, &catalog, false, &auth, |_| None).unwrap();
        let wired = crate::wiring::spawn_wired_session_with_options(
            &cfg,
            crate::wiring::build_provider_for_interactive(&cfg)
                .unwrap()
                .0,
            None,
            None,
            &crate::wiring::SessionWiringOptions::default(),
        )
        .await
        .unwrap();
        let ctrl = SessionController::with_auth_and_issues(
            wired,
            cfg,
            None,
            None,
            catalog,
            auth,
            true,
            Vec::new(),
        );
        let targets = collect_discovery_targets_with_env(&ctrl, &|k| {
            (k == "DEEPSEEK_API_KEY").then(|| "sk-ds".to_owned())
        });
        assert!(
            targets
                .iter()
                .any(|t| t.provider_id == "openai" && t.base_url == "http://127.0.0.1:11434/v1")
        );
        assert!(
            targets
                .iter()
                .any(|t| t.provider_id == "openrouter"
                    && t.base_url == "https://openrouter.ai/api/v1")
        );
        assert!(
            targets
                .iter()
                .any(|t| t.provider_id == "gw" && t.protocol == WireProtocol::OpenAiResponses)
        );
        assert!(targets.iter().any(|t| t.provider_id == "deepseek"));
        assert!(is_discovery_target_bound_with_env(
            &ctrl,
            "openrouter",
            "https://openrouter.ai/api/v1",
            WireProtocol::OpenAiChat,
            &|_| None,
        ));
        assert!(!is_discovery_target_bound_with_env(
            &ctrl,
            "openrouter",
            "https://openrouter.ai/api/v1",
            WireProtocol::OpenAiResponses,
            &|_| None,
        ));
    }
}
