//! OpenAI 与 Anthropic 兼容端点的模型元数据发现与连通性探测。
use std::time::{Duration, Instant};

use medal_core::{ProviderCapabilities, ProviderError};
use reqwest::Url;
use serde_json::Value;

use crate::{CatalogModelEntry, ModelCatalog, ModelPreset, ModelPricing, WireProtocol};

const MAX_DISCOVERY_BYTES: usize = 4 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// 连通性探测与在线模型发现结果。
#[derive(Debug, Clone)]
pub struct ProbeResult {
    /// 端点是否连通且鉴权有效（含 HTTP 404 不支持 `/models` 发现时的可达降级）。
    pub ok: bool,
    /// 请求往返耗时（毫秒）。
    pub latency_ms: u64,
    /// 面向人类展示的探测诊断结论。
    pub message: String,
    /// 从远端 `/models` 端点发现并标准化后的模型目录条目。
    pub discovered_models: Vec<CatalogModelEntry>,
    // 保留网关显式声明的字段，稍后 models.dev 刷新时仍能正确区分默认值。
    overrides: std::collections::BTreeMap<String, GatewayOverrides>,
}

#[derive(Debug, Clone)]
struct GatewayOverrides {
    context: Option<u64>,
    output: Option<u64>,
    reasoning: Option<bool>,
    tools: Option<bool>,
    pricing: Option<ModelPricing>,
}

impl GatewayOverrides {
    fn read(model: &Value) -> Self {
        let limit = |field: &str| model[field].as_u64().filter(|v| *v > 0);
        Self {
            context: ["context_window", "context_length", "max_input_tokens"]
                .into_iter()
                .find_map(limit),
            output: limit("max_output_tokens"),
            reasoning: model["reasoning"].as_bool(),
            tools: model["tool_call"].as_bool(),
            pricing: parse_token_prices(&model["pricing"]),
        }
    }

    fn apply(&self, entry: &mut CatalogModelEntry) {
        let caps = &mut entry.capabilities;
        if let Some(n) = self.context {
            caps.context_window = n;
        }
        if let Some(n) = self.output {
            caps.max_output_tokens = n;
        }
        if let Some(value) = self.reasoning {
            caps.supports_thinking = value;
        }
        if let Some(value) = self.tools {
            caps.supports_tool_use = value;
        }
        entry.pricing = self.pricing.or(entry.pricing);
    }
}

impl ProbeResult {
    /// 从目录补齐能力和价格。仅在同一提供商和地址下保留模型专属协议。
    pub fn models_with_defaults(&self, catalog: &ModelCatalog) -> Vec<CatalogModelEntry> {
        self.discovered_models
            .iter()
            .cloned()
            .map(|mut entry| {
                let id = &entry.model_id;
                if let Some(template) = catalog
                    .lookup(Some(&entry.provider_id), id)
                    .or_else(|| catalog.lookup(None, id))
                {
                    if template.provider_id == entry.provider_id
                        && template.base_url == entry.base_url
                    {
                        entry.protocol = template.protocol;
                        if entry.env_vars.is_empty() && !template.env_vars.is_empty() {
                            entry.env_vars.clone_from(&template.env_vars);
                        }
                    }
                    entry.capabilities.clone_from(&template.capabilities);
                    entry.pricing = template.pricing;
                    entry.max_compaction_trigger_tokens = template.max_compaction_trigger_tokens;
                    entry.supports_temperature = template.supports_temperature;
                    entry.preserve_reasoning_content = template.preserve_reasoning_content;
                    if entry.display_name == *id {
                        entry.display_name.clone_from(&template.display_name);
                    }
                    if let Some(overrides) = self.overrides.get(id) {
                        overrides.apply(&mut entry);
                    }
                } else if let Some(preset) = ModelPreset::from_model_id(id).or_else(|| {
                    id.rsplit_once('/')
                        .and_then(|(_, suffix)| ModelPreset::from_model_id(suffix))
                }) {
                    entry.capabilities = preset.capabilities;
                    entry.max_compaction_trigger_tokens =
                        preset.recommended_budget.max_compaction_trigger_tokens;
                    entry.supports_temperature = preset.protocol == WireProtocol::OpenAiChat;
                    entry.preserve_reasoning_content =
                        entry.provider_id == "deepseek" || preset.id.starts_with("deepseek");
                    if let Some(overrides) = self.overrides.get(id) {
                        overrides.apply(&mut entry);
                    }
                }
                entry
            })
            .collect()
    }
}

/// 裸网关地址默认使用 /v1。保留显式版本、代理前缀、query 参数和 DeepSeek 原生根路径。
pub(crate) fn endpoint(base: &str, resource: &str) -> Result<Url, ProviderError> {
    let mut url = Url::parse(base.trim()).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid gateway URL: {err}"),
    })?;
    let path = url.path().trim_end_matches('/');
    let prefix = if path.is_empty() && url.host_str() != Some("api.deepseek.com") {
        "/v1"
    } else {
        path
    };
    url.set_path(&format!("{prefix}/{resource}"));
    Ok(url)
}

/// 构造 Anthropic 端点 URL（`/v1/<resource>`），去重已有 `/v1`、`/v1/<resource>` 或 `/<resource>`（大小写不敏感）并完整保留 `?query` 参数。
pub(crate) fn anthropic_endpoint(base: &str, resource: &str) -> Result<Url, ProviderError> {
    let mut url = Url::parse(base.trim()).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid Anthropic base URL: {err}"),
    })?;
    let path = url.path().trim_end_matches('/');
    let lower_path = path.to_ascii_lowercase();
    let res = resource.trim_start_matches('/');
    let lower_res = res.to_ascii_lowercase();
    let v1_res_suffix = format!("/v1/{lower_res}");
    let res_suffix = format!("/{lower_res}");

    let full_path = if lower_path.ends_with(&v1_res_suffix) || lower_path.ends_with(&res_suffix) {
        path.to_owned()
    } else if lower_path.ends_with("/v1") {
        format!("{path}/{res}")
    } else {
        format!("{path}/v1/{res}")
    };
    url.set_path(&full_path);
    Ok(url)
}

/// 仅读取匹配模型的能力和价格，不接收网关提供的路由、凭据或权限配置。
pub async fn discover_gateway_model(
    entry: &CatalogModelEntry,
    api_key: Option<&str>,
) -> Result<Option<CatalogModelEntry>, ProviderError> {
    let Some(base) = &entry.base_url else {
        return Ok(None);
    };
    let url = endpoint(base, "models")?;
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none());
    if crate::http::is_loopback_url(&url) {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(crate::http::map_reqwest_error)?;
    let mut req = client.get(url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let mut resp = req
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(crate::http::map_reqwest_error)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(crate::http::map_reqwest_error)? {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(ProviderError::InvalidRequest {
                message: "gateway model list exceeds 4 MiB".to_owned(),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    let data = serde_json::from_slice(&bytes).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid gateway model list: {err}"),
    })?;
    Ok(merge_model(entry, &data))
}

fn merge_model(entry: &CatalogModelEntry, data: &Value) -> Option<CatalogModelEntry> {
    let model = data["data"]
        .as_array()?
        .iter()
        .find(|m| m["id"].as_str() == Some(&entry.model_id))?;
    Some(apply_gateway_model_fields(entry, model))
}

fn apply_gateway_model_fields(seed: &CatalogModelEntry, model: &Value) -> CatalogModelEntry {
    let mut merged = seed.clone();
    GatewayOverrides::read(model).apply(&mut merged);
    merged
}

fn gemini_models_url(base: &str) -> Result<Url, ProviderError> {
    let mut url = Url::parse(base).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid Gemini base URL: {err}"),
    })?;
    let path = url.path().trim_end_matches('/');
    url.set_path(&format!("{path}/v1beta/models"));
    Ok(url)
}

fn ollama_tags_url(base: &str) -> Result<Url, ProviderError> {
    let mut url = Url::parse(base).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid Ollama base URL: {err}"),
    })?;
    let path = url.path().trim_end_matches('/');
    url.set_path(&format!("{path}/api/tags"));
    Ok(url)
}

fn parse_gemini_discovered_models(
    provider_id: &str,
    base_url: &str,
    data: &Value,
) -> Vec<CatalogModelEntry> {
    let Some(items) = data["models"].as_array() else {
        return Vec::new();
    };
    let norm_provider = provider_id.trim().to_ascii_lowercase();
    items
        .iter()
        .filter_map(|item| {
            let raw_name = item["name"].as_str()?.trim();
            let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
            if id.is_empty() {
                return None;
            }
            let display_name = item["displayName"].as_str().unwrap_or(id).to_owned();
            let context_window = item["inputTokenLimit"].as_u64().unwrap_or(1_048_576);
            let max_output_tokens = item["outputTokenLimit"].as_u64().unwrap_or(65_536);
            Some(CatalogModelEntry {
                provider_id: norm_provider.clone(),
                model_id: id.to_owned(),
                display_name,
                protocol: WireProtocol::GoogleGemini,
                base_url: Some(base_url.to_owned()),
                env_vars: vec!["GEMINI_API_KEY".to_owned()],
                capabilities: ProviderCapabilities {
                    context_window,
                    max_output_tokens,
                    supports_thinking: true,
                    supports_prompt_cache: true,
                    supports_tool_use: true,
                },
                preserve_reasoning_content: false,
                supports_temperature: true,
                pricing: None,
                max_compaction_trigger_tokens: None,
            })
        })
        .collect()
}

fn parse_ollama_discovered_models(
    provider_id: &str,
    base_url: &str,
    data: &Value,
) -> Vec<CatalogModelEntry> {
    let Some(items) = data["models"].as_array() else {
        return Vec::new();
    };
    let norm_provider = provider_id.trim().to_ascii_lowercase();
    items
        .iter()
        .filter_map(|item| {
            let id = item["name"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            Some(CatalogModelEntry {
                provider_id: norm_provider.clone(),
                model_id: id.to_owned(),
                display_name: id.to_owned(),
                protocol: WireProtocol::OllamaNative,
                base_url: Some(base_url.to_owned()),
                env_vars: Vec::new(),
                capabilities: ProviderCapabilities {
                    context_window: 32_768,
                    max_output_tokens: 8_192,
                    supports_thinking: true,
                    supports_prompt_cache: false,
                    supports_tool_use: true,
                },
                preserve_reasoning_content: false,
                supports_temperature: true,
                pricing: None,
                max_compaction_trigger_tokens: None,
            })
        })
        .collect()
}

fn anthropic_models_url(base: &str) -> Result<Url, ProviderError> {
    anthropic_endpoint(base, "models")
}

async fn read_bounded_json(mut resp: reqwest::Response) -> Result<Value, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| err.to_string())? {
        if bytes.len() + chunk.len() > MAX_DISCOVERY_BYTES {
            return Err("gateway model list exceeds 4 MiB".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|err| format!("invalid model list JSON: {err}"))
}

fn parse_openai_discovered_models(
    provider_id: &str,
    protocol: WireProtocol,
    base_url: &str,
    data: &Value,
) -> Vec<CatalogModelEntry> {
    let Some(items) = data["data"].as_array() else {
        return Vec::new();
    };
    let norm_provider = provider_id.trim().to_ascii_lowercase();
    let preserve_reasoning = norm_provider == "deepseek";
    items
        .iter()
        .filter_map(|item| {
            let id = item["id"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let display_name = item["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
            let seed = CatalogModelEntry {
                provider_id: norm_provider.clone(),
                model_id: id.to_owned(),
                display_name,
                protocol,
                base_url: Some(base_url.to_owned()),
                env_vars: Vec::new(),
                capabilities: ProviderCapabilities::default(),
                preserve_reasoning_content: preserve_reasoning,
                supports_temperature: protocol == WireProtocol::OpenAiChat,
                pricing: None,
                max_compaction_trigger_tokens: None,
            };
            Some(apply_gateway_model_fields(&seed, item))
        })
        .collect()
}

fn parse_anthropic_discovered_models(
    provider_id: &str,
    base_url: &str,
    data: &Value,
) -> Vec<CatalogModelEntry> {
    let Some(items) = data["data"].as_array() else {
        return Vec::new();
    };
    let norm_provider = provider_id.trim().to_ascii_lowercase();
    items
        .iter()
        .filter_map(|item| {
            let id = item["id"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let display_name = item["display_name"]
                .as_str()
                .or_else(|| item["name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
            let mut entry = CatalogModelEntry {
                provider_id: norm_provider.clone(),
                model_id: id.to_owned(),
                display_name,
                protocol: WireProtocol::AnthropicMessages,
                base_url: Some(base_url.to_owned()),
                env_vars: Vec::new(),
                capabilities: ProviderCapabilities::claude_5_6(),
                preserve_reasoning_content: false,
                supports_temperature: false,
                pricing: None,
                max_compaction_trigger_tokens: None,
            };
            GatewayOverrides::read(item).apply(&mut entry);
            Some(entry)
        })
        .collect()
}

/// 探测指定提供商或自定义网关的连通性与鉴权状态，并在支持时解析远端 `/models` 目录。
#[allow(clippy::too_many_lines)]
pub async fn probe_provider_connection(
    protocol: WireProtocol,
    provider_id: &str,
    base_url: &str,
    api_key: Option<&str>,
) -> ProbeResult {
    let started = Instant::now();
    let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let url = match protocol {
        WireProtocol::AnthropicMessages => anthropic_models_url(base_url),
        WireProtocol::GoogleGemini => gemini_models_url(base_url),
        WireProtocol::OllamaNative => ollama_tags_url(base_url),
        WireProtocol::OpenAiChat
        | WireProtocol::OpenAiResponses
        | WireProtocol::AzureOpenAi
        | WireProtocol::AwsBedrock
        | WireProtocol::GoogleVertex => endpoint(base_url, "models"),
    };
    let url = match url {
        Ok(u) => u,
        Err(err) => return probe_fail(elapsed_ms(), err.to_string()),
    };

    let mut builder = reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if crate::http::is_loopback_url(&url) {
        builder = builder.no_proxy();
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(err) => return probe_fail(elapsed_ms(), format!("failed to build HTTP client: {err}")),
    };

    let cleaned_key = api_key.map(str::trim).filter(|k| !k.is_empty());
    // 与 config.rs / catalog.rs 保持一致：Anthropic 协议不支持无密钥运行
    if protocol == WireProtocol::AnthropicMessages && cleaned_key.is_none() {
        return probe_fail(
            elapsed_ms(),
            "Anthropic protocol requires an API key".to_owned(),
        );
    }
    let is_deepseek =
        provider_id.eq_ignore_ascii_case("deepseek") || crate::http::is_deepseek_base_url(base_url);
    let send_probe = |anthropic_legacy: bool| {
        let mut req = client.get(url.clone());
        req = match protocol {
            WireProtocol::AnthropicMessages => {
                if is_deepseek {
                    let b = req.header("anthropic-version", "2023-06-01");
                    if let Some(key) = cleaned_key {
                        b.bearer_auth(key)
                    } else {
                        b
                    }
                } else if anthropic_legacy {
                    let b = req.header("anthropic-version", "2023-06-01");
                    if let Some(key) = cleaned_key {
                        b.header("x-api-key", key)
                    } else {
                        b
                    }
                } else {
                    let b = req.header("anthropic-version", "2026-10-21");
                    if let Some(key) = cleaned_key {
                        b.bearer_auth(key)
                    } else {
                        b
                    }
                }
            }
            WireProtocol::GoogleGemini => {
                if let Some(key) = cleaned_key {
                    req.header("x-goog-api-key", key)
                } else {
                    req
                }
            }
            WireProtocol::AzureOpenAi => {
                if let Some(key) = cleaned_key {
                    req.header("api-key", key)
                } else {
                    req
                }
            }
            WireProtocol::OllamaNative => req,
            WireProtocol::OpenAiChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::AwsBedrock
            | WireProtocol::GoogleVertex => {
                if let Some(key) = cleaned_key {
                    req.bearer_auth(key)
                } else {
                    req
                }
            }
        };
        req.send()
    };

    let mut resp = match send_probe(false).await {
        Ok(r) => r,
        Err(err) => {
            return probe_fail(
                elapsed_ms(),
                format!("connection failed: {}", err.without_url()),
            );
        }
    };
    // 兼容传统 2023-06-01 + x-api-key 的 Anthropic 端点：仅当降级响应为 2xx 时才替换，
    // 绝不允许将 401/403 无效密钥响应替换为 404（后者会被视为可达）。
    if protocol == WireProtocol::AnthropicMessages
        && cleaned_key.is_some()
        && !is_deepseek
        && matches!(resp.status().as_u16(), 400 | 401 | 403)
        && let Ok(fallback) = send_probe(true).await
        && fallback.status().is_success()
    {
        resp = fallback;
    }
    handle_probe_response(protocol, provider_id, base_url, resp, elapsed_ms()).await
}

fn probe_fail(latency_ms: u64, message: String) -> ProbeResult {
    ProbeResult {
        ok: false,
        latency_ms,
        message,
        discovered_models: Vec::new(),
        overrides: std::collections::BTreeMap::new(),
    }
}

async fn handle_probe_response(
    protocol: WireProtocol,
    provider_id: &str,
    base_url: &str,
    resp: reqwest::Response,
    latency: u64,
) -> ProbeResult {
    let status = resp.status();
    match status.as_u16() {
        200..=299 => match read_bounded_json(resp).await {
            Ok(data) => {
                let discovered = match protocol {
                    WireProtocol::AnthropicMessages => {
                        parse_anthropic_discovered_models(provider_id, base_url, &data)
                    }
                    WireProtocol::GoogleGemini => {
                        parse_gemini_discovered_models(provider_id, base_url, &data)
                    }
                    WireProtocol::OllamaNative => {
                        parse_ollama_discovered_models(provider_id, base_url, &data)
                    }
                    WireProtocol::OpenAiChat
                    | WireProtocol::OpenAiResponses
                    | WireProtocol::AzureOpenAi
                    | WireProtocol::AwsBedrock
                    | WireProtocol::GoogleVertex => {
                        parse_openai_discovered_models(provider_id, protocol, base_url, &data)
                    }
                };
                let count = discovered.len();
                ProbeResult {
                    ok: true,
                    latency_ms: latency,
                    message: format!("Connected ({latency}ms) · {count} model(s) discovered"),
                    discovered_models: discovered,
                    overrides: data["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|m| {
                            Some((
                                m["id"].as_str()?.trim().to_owned(),
                                GatewayOverrides::read(m),
                            ))
                        })
                        .collect(),
                }
            }
            Err(msg) => ProbeResult {
                ok: true,
                latency_ms: latency,
                message: format!("Connected ({latency}ms) · model list unreadable ({msg})"),
                discovered_models: Vec::new(),
                overrides: std::collections::BTreeMap::new(),
            },
        },
        401 | 403 => probe_fail(
            latency,
            format!("Authentication rejected (HTTP {})", status.as_u16()),
        ),
        404 => {
            let msg = if protocol == WireProtocol::AnthropicMessages {
                "Endpoint reachable (HTTP 404 on /v1/models; listing unsupported)"
            } else {
                "Endpoint reachable (HTTP 404 on /models; model discovery unsupported)"
            };
            ProbeResult {
                ok: true,
                latency_ms: latency,
                message: format!("{msg} ({latency}ms)"),
                discovered_models: Vec::new(),
                overrides: std::collections::BTreeMap::new(),
            }
        }
        other => probe_fail(latency, format!("HTTP {other}")),
    }
}

// 网关的 prompt/completion 单位为美元/token，目录和账单使用美元/百万 token。
fn parse_token_prices(pricing: &Value) -> Option<ModelPricing> {
    let rate = |name: &str| {
        let value = &pricing[name];
        let number = value
            .as_f64()
            .or_else(|| value.as_str()?.parse::<f64>().ok())?;
        let price = number * 1_000_000.0;
        (price.is_finite() && price >= 0.0).then_some(price)
    };
    Some(ModelPricing {
        input_per_mtok: rate("prompt")?,
        output_per_mtok: rate("completion")?,
        cache_read_per_mtok: rate("input_cache_read"),
        cache_write_per_mtok: rate("input_cache_write"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ModelCatalog;
    use serde_json::json;

    #[test]
    fn gateway_paths_preserve_custom_prefixes_query_params_and_native_deepseek() {
        for (base, expected) in [
            ("http://localhost:3425/", "/v1/responses"),
            ("http://localhost:3425/v1", "/v1/responses"),
            ("https://example.org/proxy/v2/", "/proxy/v2/responses"),
            ("https://api.deepseek.com", "/responses"),
        ] {
            assert_eq!(endpoint(base, "responses").unwrap().path(), expected);
        }

        let with_query = endpoint(
            "https://azure.example.com/openai/deployments/gpt5?api-version=2025-04-01",
            "chat/completions",
        )
        .unwrap();
        assert_eq!(
            with_query.as_str(),
            "https://azure.example.com/openai/deployments/gpt5/chat/completions?api-version=2025-04-01"
        );

        let ant_query = anthropic_endpoint(
            "https://proxy.corp.internal/anthropic?tenant=acme&v=2",
            "messages",
        )
        .unwrap();
        assert_eq!(
            ant_query.as_str(),
            "https://proxy.corp.internal/anthropic/v1/messages?tenant=acme&v=2"
        );

        // 去重 /v1/messages、/messages 与大小写不敏感的 /V1，但不误伤非段边界前缀（如 /my-messages）
        for (base, expected) in [
            ("https://api.anthropic.com/v1/messages", "/v1/messages"),
            ("https://api.anthropic.com/V1/messages/", "/V1/messages"),
            (
                "https://proxy.corp/anthropic/messages",
                "/anthropic/messages",
            ),
            ("https://proxy.corp/anthropic/V1/", "/anthropic/V1/messages"),
            ("https://proxy.corp/my-messages", "/my-messages/v1/messages"),
        ] {
            assert_eq!(
                anthropic_endpoint(base, "messages").unwrap().path(),
                expected,
                "base={base}"
            );
        }
    }

    #[test]
    fn model_lookup_is_exact_and_accepts_decimal_strings() {
        let catalog = ModelCatalog::builtin();
        let seed = catalog.lookup(None, "deepseek-flash").unwrap();
        let mut list = json!({"data":[{"id":"another","context_length":1_000_000,
            "max_output_tokens":393_216,"pricing":{"prompt":"0.00000015","completion":"0.0000006","input_cache_read":"0.000000003"}}]});
        assert!(merge_model(seed, &list).is_none());
        list["data"][0]["id"] = json!(seed.model_id);
        let found = merge_model(seed, &list).unwrap();
        assert_eq!(found.recommended_budget().context_window, 1_000_000);
        assert_eq!(found.capabilities.max_output_tokens, 393_216);
        let pricing = found.pricing.unwrap();
        assert!((pricing.cache_read_per_mtok.unwrap() - 0.003).abs() < 1e-10);
        assert!((pricing.input_per_mtok - 0.15).abs() < 1e-10);
        assert!((pricing.output_per_mtok - 0.60).abs() < 1e-10);
    }

    #[test]
    fn discovery_preserves_model_protocol_only_on_the_matching_endpoint() {
        let catalog = ModelCatalog::builtin();
        let mut result = ProbeResult {
            ok: true,
            latency_ms: 1,
            message: String::new(),
            discovered_models: parse_openai_discovered_models(
                "openai",
                WireProtocol::OpenAiChat,
                "https://api.openai.com/v1",
                &json!({"data":[{"id":"gpt-6.3-astra"}]}),
            ),
            overrides: std::collections::BTreeMap::new(),
        };
        assert_eq!(
            result.models_with_defaults(&catalog)[0].protocol,
            WireProtocol::OpenAiResponses
        );
        result.discovered_models[0].base_url = Some("https://gateway.invalid/v1".to_owned());
        assert_eq!(
            result.models_with_defaults(&catalog)[0].protocol,
            WireProtocol::OpenAiChat
        );
    }

    #[test]
    fn model_defaults_fill_gaps_without_moving_credentials_or_overwriting_explicit_limits() {
        let catalog = ModelCatalog::from_models_dev_json(
            r#"{
            "origin": {"api":"https://origin.invalid","env":["ORIGIN_API_KEY"],
            "models":{"coder":{"name":"Coder","limit":{"context":32000,"output":4096},
                "cost":{"input":1,"output":3},"reasoning":true,"tool_call":true}}}
        }"#,
        )
        .unwrap();
        let data = json!({"data":[{"id":"origin/coder","context_window":64000,"reasoning":false}]});
        let url = "https://gateway.invalid/v1";
        let result = ProbeResult {
            ok: true,
            latency_ms: 1,
            message: String::new(),
            discovered_models: parse_openai_discovered_models(
                "custom",
                WireProtocol::OpenAiChat,
                url,
                &data,
            ),
            overrides: [(
                "origin/coder".to_owned(),
                GatewayOverrides::read(&data["data"][0]),
            )]
            .into(),
        };
        let models = result.models_with_defaults(&catalog);
        let entry = &models[0];
        assert_eq!(entry.provider_id, "custom");
        assert_eq!(entry.model_id, "origin/coder");
        assert_eq!(entry.protocol, WireProtocol::OpenAiChat);
        assert_eq!(entry.base_url.as_deref(), Some(url));
        assert_eq!(entry.env_vars, Vec::<String>::new());
        assert_eq!(entry.capabilities.context_window, 64000);
        assert_eq!(entry.capabilities.max_output_tokens, 4096);
        assert!(!entry.capabilities.supports_thinking);
        assert!(entry.capabilities.supports_tool_use);
        assert!((entry.pricing.unwrap().input_per_mtok - 1.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn probe_provider_connection_discovers_models_and_classifies_statuses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn spawn_once_server(
            expected_path: &'static str,
            expected_header: &'static str,
            status: &'static str,
            body: &'static str,
        ) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.contains(expected_path), "unexpected request: {req}");
                assert!(
                    req.to_ascii_lowercase()
                        .contains(&expected_header.to_ascii_lowercase()),
                    "missing expected header {expected_header} in: {req}"
                );
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(raw.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            });
            format!("http://{addr}")
        }

        // 1. OpenAI 200 discovery
        let openai_url = spawn_once_server(
            "GET /v1/models ",
            "authorization: bearer sk-test",
            "200 OK",
            r#"{"data":[{"id":"custom-coder","context_window":128000,"max_output_tokens":16384,"reasoning":true}]}"#,
        )
        .await;
        let res = probe_provider_connection(
            WireProtocol::OpenAiChat,
            "custom-gw",
            &openai_url,
            Some("sk-test"),
        )
        .await;
        assert!(res.ok, "{}", res.message);
        assert_eq!(res.discovered_models.len(), 1);
        assert_eq!(res.discovered_models[0].model_id, "custom-coder");
        assert_eq!(
            res.discovered_models[0].capabilities.context_window,
            128_000
        );

        // 2. Anthropic 2026-10-21 Bearer 200 discovery
        let ant_url = spawn_once_server(
            "GET /v1/models ",
            "authorization: bearer sk-ant-test",
            "200 OK",
            r#"{"data":[{"id":"claude-sonnet-5-6","display_name":"Claude Sonnet 5.6"}]}"#,
        )
        .await;
        let res = probe_provider_connection(
            WireProtocol::AnthropicMessages,
            "anthropic",
            &ant_url,
            Some("sk-ant-test"),
        )
        .await;
        assert!(res.ok, "{}", res.message);
        assert_eq!(res.discovered_models.len(), 1);
        assert_eq!(res.discovered_models[0].display_name, "Claude Sonnet 5.6");

        // 3. 401 auth rejection
        let err_url = spawn_once_server(
            "GET /v1/models ",
            "authorization: bearer bad",
            "401 Unauthorized",
            r#"{"error":"invalid key"}"#,
        )
        .await;
        let res = probe_provider_connection(
            WireProtocol::OpenAiResponses,
            "openai",
            &err_url,
            Some("bad"),
        )
        .await;
        assert!(!res.ok);
        assert!(res.message.contains("401"));

        // 4. 404 fallback reachable
        let not_found_url =
            spawn_once_server("GET /v1/models ", "host:", "404 Not Found", "{}").await;
        let res =
            probe_provider_connection(WireProtocol::OpenAiChat, "ollama", &not_found_url, None)
                .await;
        assert!(res.ok, "{}", res.message);
        assert_eq!(res.discovered_models, Vec::<CatalogModelEntry>::new());
    }

    #[tokio::test]
    async fn probe_provider_connection_falls_back_to_legacy_anthropic_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let legacy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let legacy_addr = legacy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = legacy_listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let (status, body) = if idx == 0 {
                    assert!(req.contains("anthropic-version: 2026-10-21"), "{req}");
                    assert!(req.contains("authorization: bearer sk-legacy"), "{req}");
                    ("401 Unauthorized", r#"{"error":"use x-api-key"}"#)
                } else {
                    assert!(req.contains("anthropic-version: 2023-06-01"), "{req}");
                    assert!(req.contains("x-api-key: sk-legacy"), "{req}");
                    (
                        "200 OK",
                        r#"{"data":[{"id":"claude-3-7-sonnet","display_name":"Claude 3.7"}]}"#,
                    )
                };
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(raw.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let legacy_res = probe_provider_connection(
            WireProtocol::AnthropicMessages,
            "anthropic",
            &format!("http://{legacy_addr}"),
            Some("sk-legacy"),
        )
        .await;
        assert!(legacy_res.ok, "{}", legacy_res.message);
        assert_eq!(legacy_res.discovered_models.len(), 1);
        assert_eq!(
            legacy_res.discovered_models[0].model_id,
            "claude-3-7-sonnet"
        );

        // 401 -> legacy 404 不得误报为 ok=true（仍保留原始 401 拒绝结果）
        let reject_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reject_addr = reject_listener.local_addr().unwrap();
        tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = reject_listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await.unwrap();
                let (status, body) = if idx == 0 {
                    ("401 Unauthorized", r#"{"error":"invalid api key"}"#)
                } else {
                    ("404 Not Found", r#"{"error":"not found"}"#)
                };
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(raw.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let reject_res = probe_provider_connection(
            WireProtocol::AnthropicMessages,
            "anthropic",
            &format!("http://{reject_addr}"),
            Some("sk-bad"),
        )
        .await;
        assert!(!reject_res.ok, "401 must not turn into ok via 404 fallback");
        assert!(reject_res.message.contains("401"), "{}", reject_res.message);

        // 无密钥 Anthropic 探测直接失败（与 config.rs / catalog.rs 一致）
        let keyless_ant = probe_provider_connection(
            WireProtocol::AnthropicMessages,
            "anthropic",
            &format!("http://{reject_addr}"),
            None,
        )
        .await;
        assert!(!keyless_ant.ok);
        assert!(keyless_ant.message.contains("requires an API key"));
    }

    #[test]
    fn probe_models_with_defaults_applies_preset_fallback_and_preserves_gateway_override() {
        let data = json!({
            "data": [
                {"id": "deepseek-v4.1-flash"},
                {"id": "workbuddy-ai/deepseek-v4.1-flash", "context_window": 512_000}
            ]
        });
        let discovered = parse_openai_discovered_models(
            "my-gateway",
            WireProtocol::OpenAiChat,
            "https://gateway.example.com/v1",
            &data,
        );
        let probe = ProbeResult {
            ok: true,
            latency_ms: 10,
            message: "ok".to_owned(),
            discovered_models: discovered,
            overrides: data["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    (
                        m["id"].as_str().unwrap().to_owned(),
                        GatewayOverrides::read(m),
                    )
                })
                .collect(),
        };

        let models = probe.models_with_defaults(&ModelCatalog::builtin());
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "deepseek-v4.1-flash");
        assert_eq!(models[0].capabilities.context_window, 1_000_000);
        assert!(models[0].preserve_reasoning_content);
        assert_eq!(models[1].model_id, "workbuddy-ai/deepseek-v4.1-flash");
        assert_eq!(models[1].capabilities.context_window, 512_000);
    }
}
