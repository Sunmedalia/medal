//! Translate catalog and configuration snapshots into frontend-independent model options.
use crate::auth::{AuthStore, normalize_provider_id};
use crate::config::{
    ApiKeySource, CustomModelConfig, FileConfig, ResolvedConfig, build_effective_catalog_entry,
    resolve_api_key_with_source,
};
use crate::controller::SessionController;
use medal_protocol::model::ModelOption;
use medal_provider::{CatalogModelEntry, ModelCatalog, WireProtocol};
use std::collections::BTreeMap;
pub(crate) const CORE_PROVIDERS: [(&str, &str, &str, WireProtocol); 3] = [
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

pub(crate) fn catalog_default_base_for_provider(
    catalog: &ModelCatalog,
    provider_id: &str,
) -> Option<String> {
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
    let (auth_ready, auth_tag) = medal_app::credentials::summarize_model_auth_status(
        crate::config::credential_target(&effective),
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
