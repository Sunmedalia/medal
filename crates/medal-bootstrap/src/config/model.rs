//! 模型目录条目、提供商作用域端点与凭据隔离解析及运行时 `/model` 切换。

use medal_core::ReasoningEffort;
use medal_provider::{CatalogModelEntry, ModelCatalog, ModelPreset, WireProtocol};

use crate::LaunchOptions;
use crate::auth::{AuthStore, normalize_provider_id};
use crate::error::CliError;

use super::resolve::{resolve_max_tokens, resolve_network_config};
use super::{ApiKeySource, CustomModelConfig, FileConfig, ResolvedConfig};

pub(super) fn resolve_model_entry(
    cli: &LaunchOptions,
    proj: &FileConfig,
    glob: &FileConfig,
    catalog: &ModelCatalog,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (String, CatalogModelEntry, Option<CustomModelConfig>) {
    let env_model = env_lookup("MEDAL_MODEL")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let env_provider = env_lookup("MEDAL_PROVIDER")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let model_layer = if let Some(ref m) = cli.model {
        Some((0u8, m.clone()))
    } else if let Some(ref m) = env_model {
        Some((1u8, m.clone()))
    } else if let Some(ref m) = proj.model {
        Some((2u8, m.clone()))
    } else {
        glob.model.as_ref().map(|m| (3u8, m.clone()))
    };
    let provider_layer = if let Some(ref p) = cli.provider {
        Some((0u8, p.clone()))
    } else if let Some(ref p) = env_provider {
        Some((1u8, p.clone()))
    } else if let Some(ref p) = proj.provider {
        Some((2u8, p.clone()))
    } else {
        glob.provider.as_ref().map(|p| (3u8, p.clone()))
    };

    let (provider_hint, explicit_model) = match (model_layer, provider_layer) {
        (None, None) => {
            if has_anthropic_default_credential(auth, env_lookup) {
                (None, None)
            } else if let Some((p, m)) = pick_configured_auth_default(auth, catalog, proj, glob) {
                (Some(p), Some(m))
            } else {
                (None, None)
            }
        }
        (None, Some((_, p))) => (Some(p), None),
        (Some((_, m)), None) => (None, Some(m)),
        (Some((ml, m)), Some((pl, p))) => match ml.cmp(&pl) {
            std::cmp::Ordering::Equal => (Some(p), Some(m)),
            std::cmp::Ordering::Greater => {
                let pid = normalize_provider_id(&p);
                let lower_provider = match ml {
                    1 => env_provider.as_deref(),
                    2 => proj.provider.as_deref(),
                    3 => glob.provider.as_deref(),
                    _ => None,
                };
                let same_layer_provider =
                    lower_provider.map(normalize_provider_id).as_deref() == Some(pid.as_str());
                let custom_matches = proj
                    .models
                    .get(&m)
                    .or_else(|| glob.models.get(&m))
                    .is_some_and(|c| c.matches_provider(Some(&pid)));
                let keep_lower_model = same_layer_provider
                    || custom_matches
                    || catalog.lookup(Some(&pid), &m).is_some();
                (Some(p), keep_lower_model.then_some(m))
            }
            std::cmp::Ordering::Less => {
                // 模型在更高层级指定（如 `medal -c` / `--model`）：仅当模型明显属于其他知名提供商时才剥离低层 provider。
                let pid = normalize_provider_id(&p);
                let custom_maps_to_p = proj
                    .models
                    .get(&m)
                    .or_else(|| glob.models.get(&m))
                    .is_some_and(|c| c.provider.is_some() && c.matches_provider(Some(&pid)));
                let lower_same_model = (ml < 1 && env_model.as_deref() == Some(m.as_str()))
                    || (ml < 2 && proj.model.as_deref() == Some(m.as_str()))
                    || (ml < 3 && glob.model.as_deref() == Some(m.as_str()));
                let belongs_elsewhere = !custom_maps_to_p
                    && !lower_same_model
                    && (catalog
                        .lookup(None, &m)
                        .is_some_and(|e| normalize_provider_id(&e.provider_id) != pid)
                        || matches!(
                            infer_provider_from_model(&m).as_str(),
                            "anthropic" | "openai" | "deepseek"
                        ) && infer_provider_from_model(&m) != pid);
                let hint = (!belongs_elsewhere).then_some(p);
                (hint, Some(m))
            }
        },
    };

    let model_id = explicit_model.unwrap_or_else(|| {
        provider_hint
            .as_deref()
            .and_then(|p| default_model_for_provider(p, catalog, proj, glob))
            .unwrap_or_else(|| "claude-sonnet-5-6".to_owned())
    });

    let custom_model =
        lookup_custom_model(catalog, proj, glob, &model_id, provider_hint.as_deref()).cloned();

    let entry = build_effective_catalog_entry(
        catalog,
        provider_hint.as_deref(),
        &model_id,
        custom_model.as_ref(),
    );
    (model_id, entry, custom_model)
}

/// 按提供商作用域匹配单个 `[models."<id>"]` 自定义配置（未指定 `provider` 时仅绑定到其规范提供商）。
pub fn custom_matches_provider_scope(
    catalog: &ModelCatalog,
    file_cfg_provider: Option<&str>,
    model_id: &str,
    custom: &CustomModelConfig,
    target_provider: Option<&str>,
) -> bool {
    let Some(target) = target_provider else {
        return true;
    };
    let norm_target = normalize_provider_id(target);
    if let Some(mine) = &custom.provider {
        return normalize_provider_id(mine) == norm_target;
    }
    let canonical =
        build_effective_catalog_entry(catalog, file_cfg_provider, model_id, Some(custom));
    normalize_provider_id(&canonical.provider_id) == norm_target
}

/// 按 `trusted_proj > glob` 且先匹配提供商再回退的顺序查找自定义模型条目，避免同名异商条目互相遮蔽。
pub(crate) fn lookup_custom_model<'a>(
    catalog: &ModelCatalog,
    proj: &'a FileConfig,
    glob: &'a FileConfig,
    model_id: &str,
    provider: Option<&str>,
) -> Option<&'a CustomModelConfig> {
    proj.models
        .get(model_id)
        .filter(|m| {
            custom_matches_provider_scope(catalog, proj.provider.as_deref(), model_id, m, provider)
        })
        .or_else(|| {
            glob.models.get(model_id).filter(|m| {
                custom_matches_provider_scope(
                    catalog,
                    glob.provider.as_deref(),
                    model_id,
                    m,
                    provider,
                )
            })
        })
}

fn file_config_target_provider(cfg: &FileConfig, catalog: &ModelCatalog) -> Option<String> {
    if let Some(provider) = cfg
        .provider
        .as_deref()
        .map(normalize_provider_id)
        .filter(|s| !s.is_empty())
    {
        return Some(provider);
    }
    let model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let custom = cfg.models.get(model);
    let canonical = build_effective_catalog_entry(catalog, None, model, custom);
    Some(normalize_provider_id(&canonical.provider_id))
}

/// 判断配置文件顶层字段（`base_url` / `api_key_env`）是否适用于指定提供商。
pub(crate) fn file_config_applies_to_provider(
    cfg: &FileConfig,
    target_provider: &str,
    catalog: &ModelCatalog,
    allow_unscoped: bool,
) -> bool {
    let norm_target = normalize_provider_id(target_provider);
    match file_config_target_provider(cfg, catalog) {
        Some(owner) => owner == norm_target,
        None => allow_unscoped,
    }
}

/// 按提供商作用域解析 `custom > proj > glob` `api_key_env` 优先级链。
pub fn scoped_api_key_env(
    proj: Option<&FileConfig>,
    glob: Option<&FileConfig>,
    custom: Option<&CustomModelConfig>,
    target_provider: &str,
    catalog: &ModelCatalog,
    allow_unscoped_proj: bool,
    allow_unscoped_glob: bool,
) -> Option<String> {
    custom
        .and_then(|c| c.api_key_env.clone())
        .or_else(|| {
            proj.filter(|p| {
                file_config_applies_to_provider(p, target_provider, catalog, allow_unscoped_proj)
            })
            .and_then(|p| p.api_key_env.clone())
        })
        .or_else(|| {
            glob.filter(|g| {
                file_config_applies_to_provider(g, target_provider, catalog, allow_unscoped_glob)
            })
            .and_then(|g| g.api_key_env.clone())
        })
}

/// 按提供商作用域解析 `proj > glob` 顶层 `base_url` 覆盖。
pub fn scoped_file_base_url(
    proj: Option<&FileConfig>,
    glob: Option<&FileConfig>,
    target_provider: &str,
    catalog: &ModelCatalog,
    allow_unscoped_proj: bool,
    allow_unscoped_glob: bool,
) -> Option<String> {
    proj.filter(|p| {
        file_config_applies_to_provider(p, target_provider, catalog, allow_unscoped_proj)
    })
    .and_then(|p| p.base_url.clone())
    .or_else(|| {
        glob.filter(|g| {
            file_config_applies_to_provider(g, target_provider, catalog, allow_unscoped_glob)
        })
        .and_then(|g| g.base_url.clone())
    })
}

fn has_anthropic_default_credential(
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> bool {
    if auth
        .get("anthropic")
        .is_some_and(crate::auth::StoredCredential::has_secret)
    {
        return true;
    }
    ["ANTHROPIC_API_KEY", "MEDAL_API_KEY"]
        .into_iter()
        .any(|name| env_lookup(name).is_some_and(|v| !v.trim().is_empty()))
}

fn default_model_for_provider(
    provider_raw: &str,
    catalog: &ModelCatalog,
    proj: &FileConfig,
    glob: &FileConfig,
) -> Option<String> {
    let pid = normalize_provider_id(provider_raw);
    match pid.as_str() {
        "anthropic" => return Some("claude-sonnet-5-6".to_owned()),
        "openai" => return Some("gpt-6.3-astra".to_owned()),
        "deepseek" => return Some("deepseek-flash".to_owned()),
        "google" | "gemini" => return Some("gemini-2.5-pro".to_owned()),
        "ollama" => return Some("qwen3:32b".to_owned()),
        _ => {}
    }
    proj.models
        .iter()
        .chain(glob.models.iter())
        .find(|(_, cfg)| cfg.matches_provider(Some(&pid)) && cfg.provider.is_some())
        .map(|(id, _)| id.clone())
        .or_else(|| {
            catalog
                .list_entries(Some(&pid))
                .into_iter()
                .next()
                .map(|e| e.model_id.clone())
        })
}

pub fn pick_configured_auth_default(
    auth: &AuthStore,
    catalog: &ModelCatalog,
    proj: &FileConfig,
    glob: &FileConfig,
) -> Option<(String, String)> {
    for core in ["openai", "deepseek"] {
        if auth
            .get(core)
            .is_some_and(crate::auth::StoredCredential::has_secret)
            && let Some(model) = default_model_for_provider(core, catalog, proj, glob)
        {
            return Some((core.to_owned(), model));
        }
    }
    for (pid, cred) in &auth.providers {
        let key_empty = !cred.has_secret();
        if key_empty
            && (cred.base_url().is_none()
                || pid == "anthropic"
                || cred.protocol() == Some(WireProtocol::AnthropicMessages))
        {
            continue;
        }
        if let Some(model) = default_model_for_provider(pid, catalog, proj, glob) {
            return Some((pid.clone(), model));
        }
    }
    None
}

#[derive(Clone, Copy)]
pub(super) struct EndpointScope<'a> {
    proj: &'a FileConfig,
    glob: &'a FileConfig,
    catalog: &'a ModelCatalog,
    allow_unscoped: bool,
}

impl<'a> EndpointScope<'a> {
    pub(super) const fn new(
        proj: &'a FileConfig,
        glob: &'a FileConfig,
        catalog: &'a ModelCatalog,
        allow_unscoped: bool,
    ) -> Self {
        Self {
            proj,
            glob,
            catalog,
            allow_unscoped,
        }
    }
}

/// 判断命令行 `--base-url` 是否应作用于指定提供商（已显式 `--provider` 时严格按其限定）。
pub fn cli_base_url_applies_to_provider(
    cli_base_url: Option<&str>,
    cli_provider: Option<&str>,
    active_provider: &str,
    target_provider: &str,
    has_saved_cred: bool,
) -> bool {
    let Some(base_url) = cli_base_url else {
        return false;
    };
    let target = normalize_provider_id(target_provider);
    if let Some(explicit_provider) = cli_provider {
        return normalize_provider_id(explicit_provider) == target;
    }
    if target == normalize_provider_id(active_provider) {
        return true;
    }
    !has_saved_cred && target == "openai" && medal_provider::is_local_or_lan_base_url(base_url)
}

pub(super) fn resolve_endpoint_and_key(
    cli_base_url: Option<&str>,
    scope: EndpointScope<'_>,
    custom_model: Option<&CustomModelConfig>,
    catalog_entry: &mut CatalogModelEntry,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>, ApiKeySource) {
    let saved_cred = auth.get(&catalog_entry.provider_id);
    let catalog_default_base = catalog_entry.base_url.clone();
    let saved_base = saved_cred
        .and_then(crate::auth::StoredCredential::base_url)
        .map(str::to_owned);
    let scoped_file_base = scoped_file_base_url(
        Some(scope.proj),
        Some(scope.glob),
        &catalog_entry.provider_id,
        scope.catalog,
        scope.allow_unscoped,
        scope.allow_unscoped,
    );
    let base_url = cli_base_url
        .map(str::to_owned)
        .or(scoped_file_base)
        .or_else(|| custom_model.and_then(|c| c.base_url.clone()))
        .or(saved_base.clone())
        .or(catalog_default_base.clone());
    catalog_entry.base_url.clone_from(&base_url);

    let endpoint_matches_saved = saved_cred.is_some_and(|cred| {
        cred.base_url().map_or_else(
            || {
                base_url.as_deref().map(|u| u.trim_end_matches('/'))
                    == catalog_default_base
                        .as_deref()
                        .map(|u| u.trim_end_matches('/'))
            },
            |url| {
                base_url.as_deref().map(|u| u.trim_end_matches('/'))
                    == Some(url.trim_end_matches('/'))
            },
        )
    });
    if custom_model.and_then(|c| c.protocol).is_none()
        && endpoint_matches_saved
        && let Some(saved_proto) = saved_cred.and_then(crate::auth::StoredCredential::protocol)
        && (saved_base.is_some()
            || !matches!(
                catalog_entry.provider_id.as_str(),
                "anthropic" | "openai" | "deepseek"
            ))
    {
        catalog_entry.protocol = saved_proto;
    }

    let configured_api_env = scoped_api_key_env(
        Some(scope.proj),
        Some(scope.glob),
        custom_model,
        &catalog_entry.provider_id,
        scope.catalog,
        scope.allow_unscoped,
        scope.allow_unscoped,
    );
    let (api_key, source) = resolve_api_key_with_source(
        configured_api_env.as_deref(),
        catalog_entry,
        catalog_default_base.as_deref(),
        auth,
        env_lookup,
    );
    (base_url, api_key, source)
}

/// 在运行时基于现有会话配置解析 `/model` 切换目标（支持 `<model>` 与 `<provider>/<model>`）。
pub fn resolve_model_override(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    resolve_model_override_with_auth(
        current,
        global_cfg,
        project_cfg,
        catalog,
        target_spec,
        explicit_effort,
        &AuthStore::default(),
        env_lookup,
    )
}

/// 在运行时基于现有会话配置与 `~/.medal/auth.json` 解析 `/model` 切换目标。
#[allow(clippy::too_many_arguments)]
pub fn resolve_model_override_with_auth(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    auth: &AuthStore,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    resolve_live_target(
        current,
        global_cfg,
        project_cfg,
        catalog,
        None,
        target_spec,
        explicit_effort,
        auth,
        env_lookup,
    )
}

/// 切换模型时可由目录推断提供商。只更新凭据或设置时必须精确匹配当前提供商。
#[allow(clippy::too_many_arguments)]
pub fn resolve_live_target(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    provider: Option<&str>,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    auth: &AuthStore,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    resolve_live_target_with_base_url_override(
        current,
        global_cfg,
        project_cfg,
        catalog,
        provider,
        target_spec,
        explicit_effort,
        None,
        auth,
        env_lookup,
    )
}

/// 同 [`resolve_live_target`]，支持显式传入启动期 `--base-url` / `MEDAL_BASE_URL` 覆盖，
/// 确保 `base_url`、`api_key` 与 `api_key_source` 通过端点隔离逻辑原子解析，绝不跨厂商泄露密钥。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn resolve_live_target_with_base_url_override(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    provider: Option<&str>,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    startup_base_url_override: Option<&str>,
    auth: &AuthStore,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    let trimmed = target_spec.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse("model id must not be empty".to_owned()));
    }

    let glob = global_cfg.cloned().unwrap_or_default();
    let proj = project_cfg
        .filter(|_| current.trust_project_config || current.explicit_config_path.is_some())
        .cloned()
        .unwrap_or_default();

    // 优先查合并目录与自定义模型表；`ModelCatalog::lookup` 本身已支持 `<provider>/<model>`，
    // 未收录的带斜杠模型名（如 `workbuddy-ai/deepseek-v4.1-flash`）会原样保留到 `entry.model_id`。
    let resolved_from_catalog = catalog.lookup(provider, trimmed);
    let lookup_id = resolved_from_catalog.map_or(trimmed, |e| e.model_id.as_str());
    let provider_hint = provider.or_else(|| resolved_from_catalog.map(|e| e.provider_id.as_str()));

    let lookup_provider = if provider.is_some() || trimmed.contains('/') {
        provider_hint
    } else {
        provider
    };
    let custom_model = lookup_custom_model(catalog, &proj, &glob, trimmed, lookup_provider)
        .or_else(|| {
            (lookup_id != trimmed)
                .then(|| lookup_custom_model(catalog, &proj, &glob, lookup_id, lookup_provider))
                .flatten()
        })
        .cloned();
    let mut entry =
        build_effective_catalog_entry(catalog, provider_hint, lookup_id, custom_model.as_ref());
    let model_id = entry.model_id.clone();
    let same_provider = normalize_provider_id(&entry.provider_id)
        == normalize_provider_id(&current.catalog_entry.provider_id);
    let explicit_startup_base = startup_base_url_override
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let scoped_cli_base = explicit_startup_base.or_else(|| {
        current.cli_base_url.as_deref().filter(|_| {
            cli_base_url_applies_to_provider(
                current.cli_base_url.as_deref(),
                current.cli_provider.as_deref(),
                &current.catalog_entry.provider_id,
                &entry.provider_id,
                auth.get(&entry.provider_id).is_some(),
            )
        })
    });
    let (base_url, api_key, api_key_source) = resolve_endpoint_and_key(
        scoped_cli_base,
        EndpointScope {
            proj: &proj,
            glob: &glob,
            catalog,
            allow_unscoped: same_provider,
        },
        custom_model.as_ref(),
        &mut entry,
        auth,
        &env_lookup,
    );

    let budget = entry.recommended_budget();
    let thinking = medal_app::settings::model_thinking(
        &entry.model_id,
        entry.capabilities.supports_thinking,
        explicit_effort,
    );
    let max_tokens = resolve_max_tokens(&entry, &proj, &glob);

    let provider_filter = Some(entry.provider_id.as_str());
    let glob_model_net = glob
        .models
        .get(trimmed)
        .or_else(|| glob.models.get(lookup_id))
        .filter(|m| m.matches_provider(provider_filter));
    let proj_model_net = proj
        .models
        .get(trimmed)
        .or_else(|| proj.models.get(lookup_id))
        .filter(|m| m.matches_provider(provider_filter));
    let network = resolve_network_config(&glob, glob_model_net, &proj, proj_model_net);

    let mut next = current.clone();
    next.model_id = model_id;
    next.catalog_entry = entry;
    next.base_url = base_url;
    next.api_key = api_key;
    next.api_key_source = api_key_source;
    next.extra_headers = network.extra_headers;
    next.api_version = network.api_version;
    next.ca_cert_path = network.ca_cert_path;
    next.proxy_url = network.proxy_url;
    next.connect_timeout_secs = network.connect_timeout_secs;
    next.idle_timeout_secs = network.idle_timeout_secs;
    next.request_timeout_secs = network.request_timeout_secs;
    next.budget = budget;
    next.thinking = thinking;
    next.max_tokens = max_tokens;
    Ok(next)
}

pub fn build_effective_catalog_entry(
    catalog: &ModelCatalog,
    provider_hint: Option<&str>,
    model_id: &str,
    custom: Option<&CustomModelConfig>,
) -> CatalogModelEntry {
    let provider_hint = custom.and_then(|c| c.provider.as_deref()).or(provider_hint);
    let mut entry = if let Some(found) = catalog.lookup(provider_hint, model_id) {
        found.clone()
    } else {
        let inferred_provider = provider_hint.map_or_else(
            || infer_provider_from_model(model_id),
            str::to_ascii_lowercase,
        );
        let protocol = match inferred_provider.as_str() {
            "anthropic" => WireProtocol::AnthropicMessages,
            "google" | "gemini" => WireProtocol::GoogleGemini,
            "amazon-bedrock" | "bedrock" => WireProtocol::AwsBedrock,
            "google-vertex" | "vertex" => WireProtocol::GoogleVertex,
            "azure" => WireProtocol::AzureOpenAi,
            "ollama" => WireProtocol::OllamaNative,
            "openai" => {
                if model_id.starts_with("gpt-6")
                    || model_id.starts_with("gpt-5")
                    || model_id.starts_with("o3")
                    || model_id.starts_with("o4")
                {
                    WireProtocol::OpenAiResponses
                } else {
                    WireProtocol::OpenAiChat
                }
            }
            _ => WireProtocol::OpenAiChat,
        };
        let template = provider_hint.and_then(|_| catalog.lookup(None, model_id));
        let preset = template
            .is_none()
            .then(|| lookup_preset_fallback(model_id))
            .flatten();
        CatalogModelEntry {
            provider_id: inferred_provider.clone(),
            model_id: model_id.to_owned(),
            display_name: model_id.to_owned(),
            protocol,
            base_url: None,
            env_vars: Vec::new(),
            capabilities: template
                .map(|e| e.capabilities.clone())
                .or_else(|| preset.as_ref().map(|p| p.capabilities.clone()))
                .unwrap_or_default(),
            preserve_reasoning_content: inferred_provider == "deepseek"
                || template.is_some_and(|e| e.preserve_reasoning_content)
                || preset
                    .as_ref()
                    .is_some_and(|p| p.id.starts_with("deepseek")),
            supports_temperature: template.map_or_else(
                || {
                    preset
                        .as_ref()
                        .map_or(protocol == WireProtocol::OpenAiChat, |p| {
                            p.protocol == WireProtocol::OpenAiChat
                        })
                },
                |e| e.supports_temperature,
            ),
            pricing: template.and_then(|e| e.pricing),
            max_compaction_trigger_tokens: template
                .and_then(|e| e.max_compaction_trigger_tokens)
                .or_else(|| {
                    preset
                        .as_ref()
                        .and_then(|p| p.recommended_budget.max_compaction_trigger_tokens)
                }),
        }
    };

    if let Some(c) = custom {
        if let Some(p) = &c.provider {
            entry.provider_id = p.trim().to_ascii_lowercase();
        }
        if let Some(proto) = c.protocol {
            entry.protocol = proto;
        }
        if let Some(ctx) = c.context_window {
            entry.capabilities.context_window = ctx;
        }
        if let Some(out) = c.max_output_tokens {
            entry.capabilities.max_output_tokens = out;
        }
        if let Some(think) = c.supports_thinking {
            entry.capabilities.supports_thinking = think;
        }
        if let Some(temp) = c.supports_temperature {
            entry.supports_temperature = temp;
        }
        if let Some(preserve) = c.preserve_reasoning_content {
            entry.preserve_reasoning_content = preserve;
        }
        if let Some(cap) = c.max_compaction_trigger_tokens {
            entry.max_compaction_trigger_tokens = Some(cap);
        }
    }

    entry
}

fn lookup_preset_fallback(model_id: &str) -> Option<ModelPreset> {
    ModelPreset::from_model_id(model_id).or_else(|| {
        model_id
            .rsplit_once('/')
            .and_then(|(_, suffix)| ModelPreset::from_model_id(suffix))
    })
}

fn infer_provider_from_model(model_id: &str) -> String {
    let lower = model_id.to_ascii_lowercase();
    if lower.starts_with("claude") || lower.starts_with("opus") || lower.starts_with("sonnet") {
        "anthropic".to_owned()
    } else if lower.starts_with("gpt-") || lower.starts_with("o3") || lower.starts_with("o4") {
        "openai".to_owned()
    } else if lower.contains("deepseek") {
        "deepseek".to_owned()
    } else if lower.starts_with("gemini") {
        "google".to_owned()
    } else {
        "openai-compatible".to_owned()
    }
}

pub fn credential_target(
    entry: &CatalogModelEntry,
) -> medal_app::credentials::CredentialTarget<'_> {
    let endpoint = entry.base_url.as_deref();
    medal_app::credentials::CredentialTarget {
        provider_id: &entry.provider_id,
        protocol: entry.protocol,
        base_url: endpoint,
        env_vars: &entry.env_vars,
        local_or_lan: endpoint
            .is_some_and(|url| medal_provider::is_local_or_lan_base_url(url.trim_end_matches('/'))),
    }
}

pub fn resolve_api_key_with_source(
    configured_env: Option<&str>,
    entry: &CatalogModelEntry,
    catalog_default_base: Option<&str>,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, ApiKeySource) {
    let target = credential_target(entry);
    medal_app::credentials::resolve_api_key_with_source(
        configured_env,
        target,
        catalog_default_base,
        auth,
        env_lookup,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_gateway_deepseek_v4_1_flash_uses_1m_preset_fallback_and_honors_custom_override() {
        let catalog = ModelCatalog::builtin();

        let gateway_entry = build_effective_catalog_entry(
            &catalog,
            Some("my-gateway"),
            "deepseek-v4.1-flash",
            None,
        );
        assert_eq!(gateway_entry.provider_id, "my-gateway");
        assert_eq!(gateway_entry.capabilities.context_window, 1_000_000);
        assert_eq!(gateway_entry.capabilities.max_output_tokens, 65_536);
        assert!(gateway_entry.preserve_reasoning_content);

        let namespaced = build_effective_catalog_entry(
            &catalog,
            Some("my-gateway"),
            "workbuddy-ai/deepseek-v4.1-flash",
            None,
        );
        assert_eq!(namespaced.capabilities.context_window, 1_000_000);
        assert!(namespaced.preserve_reasoning_content);

        let custom = CustomModelConfig {
            provider: Some("my-gateway".to_owned()),
            context_window: Some(256_000),
            ..CustomModelConfig::default()
        };
        let overridden = build_effective_catalog_entry(
            &catalog,
            Some("my-gateway"),
            "deepseek-v4.1-flash",
            Some(&custom),
        );
        assert_eq!(overridden.capabilities.context_window, 256_000);
    }
}
