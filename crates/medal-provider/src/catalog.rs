//! 模型目录与定价元数据解析（兼容 `https://models.dev/api.json` 格式，Layer 2）。
//!
//! # 架构职责边界
//! - **纯数据与纯解析放在 Layer 2**：[`ModelCatalog::from_models_dev_json`] 零网络、零磁盘、
//!   100% 可离线单测；[`ModelPricing::estimate_cost_usd`] 配合 `TokenUsage` 计算每次对话开销；
//! - **缓存文件存储、TTL 与刷新时机留在 Layer 4（`medal-cli`）**：本模块提供显式调用的
//!   [`fetch_models_dev_json`] 与不可达网络时的内置兜底目录 [`ModelCatalog::builtin`]，
//!   绝不在构造函数里暗中联网或读写 `~/.medal`。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use medal_core::{ContextBudget, CoreError, ModelProvider, ProviderCapabilities};
use medal_protocol::TokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::anthropic::{AnthropicConfig, AnthropicProvider};
use crate::azure::{AzureOpenAiConfig, AzureOpenAiProvider};
use crate::bedrock::{BedrockConfig, BedrockProvider};
use crate::gemini::{DEFAULT_GEMINI_BASE_URL, GeminiConfig, GeminiProvider};
use crate::http::{HttpClientConfig, MAX_MODELS_DEV_BODY_BYTES, read_bounded_text_strict};
use crate::ollama::{DEFAULT_OLLAMA_BASE_URL, OllamaConfig, OllamaProvider};
use crate::openai::{
    ChatReasoningStyle, MaxTokensField, OpenAiConfig, OpenAiProvider, ReasoningHistoryPolicy,
    SystemRole, TemperaturePolicy,
};
use crate::openai_responses::{OpenAiResponsesConfig, OpenAiResponsesProvider};
use crate::preset::WireProtocol;
use crate::vertex::{VertexConfig, VertexProvider};

/// `models.dev` 官方公开模型目录 JSON 地址。
pub const MODELS_DEV_API_URL: &str = "https://models.dev/api.json";

/// 按百万 Token（MTok）计价的模型成本表，用于基于 [`TokenUsage`] 估算费用。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    /// 常规未缓存输入 Token 单价（USD / 1M tokens）。
    pub input_per_mtok: f64,
    /// 输出 Token 单价（USD / 1M tokens）。
    pub output_per_mtok: f64,
    /// Prompt Cache 读取单价（若厂商未提供，按常规输入单价折算）。
    pub cache_read_per_mtok: Option<f64>,
    /// Prompt Cache 写入单价（若厂商未提供，按常规输入单价折算）。
    pub cache_write_per_mtok: Option<f64>,
}

impl ModelPricing {
    /// 根据 [`TokenUsage`] 估算本次请求的费用（单位：美元 USD）。
    #[allow(clippy::cast_precision_loss)]
    pub fn estimate_cost_usd(&self, usage: TokenUsage) -> f64 {
        const MTOK: f64 = 1_000_000.0;
        let input_cost = (usage.input_tokens as f64 / MTOK) * self.input_per_mtok;
        let output_cost = (usage.output_tokens as f64 / MTOK) * self.output_per_mtok;
        let cache_read_rate = self.cache_read_per_mtok.unwrap_or(self.input_per_mtok);
        let cache_write_rate = self.cache_write_per_mtok.unwrap_or(self.input_per_mtok);
        let cache_read_cost = (usage.cache_read_tokens as f64 / MTOK) * cache_read_rate;
        let cache_write_cost = (usage.cache_write_tokens as f64 / MTOK) * cache_write_rate;
        input_cost + output_cost + cache_read_cost + cache_write_cost
    }
}

/// 目录中单个提供商名下某个模型的标准化元数据与协议方言提示。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogModelEntry {
    /// 提供商标识（小写，如 `"anthropic"`、`"openai"`、`"deepseek"`、`"openrouter"`）。
    pub provider_id: String,
    /// 模型 API ID（如 `"claude-sonnet-5-6"`、`"gpt-6.3-astra"`、`"deepseek-flash"`）。
    pub model_id: String,
    /// 面向人类展示的友好名称。
    pub display_name: String,
    /// 推断或配置的线协议类型。
    pub protocol: WireProtocol,
    /// 可选默认 API Base URL。
    pub base_url: Option<String>,
    /// 该提供商默认读取的 API Key 环境变量名列表。
    pub env_vars: Vec<String>,
    /// 上下文窗口与特性支持能力画像。
    pub capabilities: ProviderCapabilities,
    /// 是否需要在多轮 `Role::Assistant` 历史中保留 `reasoning_content`。
    pub preserve_reasoning_content: bool,
    /// 模型是否支持传统的采样 `temperature` 参数。
    pub supports_temperature: bool,
    /// 可选 Token 价格表。
    pub pricing: Option<ModelPricing>,
    /// 可选主动压缩 Token 绝对上限（例如避开 `gpt-6.3-astra` 的 272K 阶梯翻倍计费阈值）。
    pub max_compaction_trigger_tokens: Option<u64>,
}

impl CatalogModelEntry {
    /// 基于模型窗口与阶梯成本警戒线导出推荐 [`ContextBudget`]。
    pub fn recommended_budget(&self) -> ContextBudget {
        let reserve = self
            .capabilities
            .max_output_tokens
            .min(32_000)
            .min(self.capabilities.context_window / 4);
        ContextBudget {
            context_window: self.capabilities.context_window,
            reserve_output_tokens: reserve,
            compaction_threshold_percent: 80,
            max_compaction_trigger_tokens: self.max_compaction_trigger_tokens,
        }
    }
}

/// 聚合内置兜底模型与外部 `models.dev` 同步数据的确定性模型目录。
#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    entries: BTreeMap<(String, String), CatalogModelEntry>,
}

impl ModelCatalog {
    /// 构造内置离线兜底目录（覆盖 2026 主流旗舰：Claude 5.6、GPT-6.3 Astra、DeepSeek V4.1 Flash）。
    pub fn builtin() -> Self {
        let mut catalog = Self::default();
        for entry in [
            CatalogModelEntry {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-opus-5-6".to_owned(),
                display_name: "Claude Opus 5.6".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                base_url: Some("https://api.anthropic.com".to_owned()),
                env_vars: vec!["ANTHROPIC_API_KEY".to_owned()],
                capabilities: ProviderCapabilities::claude_5_6(),
                preserve_reasoning_content: false,
                supports_temperature: false,
                pricing: Some(ModelPricing {
                    input_per_mtok: 4.0,
                    output_per_mtok: 20.0,
                    cache_read_per_mtok: Some(0.20),
                    cache_write_per_mtok: Some(5.0),
                }),
                max_compaction_trigger_tokens: None,
            },
            CatalogModelEntry {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-sonnet-5-6".to_owned(),
                display_name: "Claude Sonnet 5.6".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                base_url: Some("https://api.anthropic.com".to_owned()),
                env_vars: vec!["ANTHROPIC_API_KEY".to_owned()],
                capabilities: ProviderCapabilities::claude_5_6(),
                preserve_reasoning_content: false,
                supports_temperature: false,
                pricing: Some(ModelPricing {
                    input_per_mtok: 2.0,
                    output_per_mtok: 10.0,
                    cache_read_per_mtok: Some(0.20),
                    cache_write_per_mtok: Some(2.50),
                }),
                max_compaction_trigger_tokens: None,
            },
            CatalogModelEntry {
                provider_id: "openai".to_owned(),
                model_id: "gpt-6.3-astra".to_owned(),
                display_name: "GPT-6.3 Astra".to_owned(),
                protocol: WireProtocol::OpenAiResponses,
                base_url: Some("https://api.openai.com/v1".to_owned()),
                env_vars: vec!["OPENAI_API_KEY".to_owned()],
                capabilities: ProviderCapabilities::gpt_6_3_astra(),
                preserve_reasoning_content: false,
                supports_temperature: false,
                pricing: Some(ModelPricing {
                    input_per_mtok: 8.0,
                    output_per_mtok: 40.0,
                    cache_read_per_mtok: Some(0.40),
                    cache_write_per_mtok: Some(10.0),
                }),
                max_compaction_trigger_tokens: Some(240_000),
            },
            CatalogModelEntry {
                provider_id: "deepseek".to_owned(),
                model_id: "deepseek-flash".to_owned(),
                display_name: "DeepSeek V4.1 Flash (1214)".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                base_url: Some("https://api.deepseek.com".to_owned()),
                env_vars: vec!["DEEPSEEK_API_KEY".to_owned()],
                capabilities: ProviderCapabilities::deepseek_v4_1_flash(),
                preserve_reasoning_content: true,
                supports_temperature: true,
                pricing: None,
                max_compaction_trigger_tokens: None,
            },
            CatalogModelEntry {
                provider_id: "deepseek".to_owned(),
                model_id: "deepseek-v4-pro".to_owned(),
                display_name: "DeepSeek V4 Pro".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                base_url: Some("https://api.deepseek.com".to_owned()),
                env_vars: vec!["DEEPSEEK_API_KEY".to_owned()],
                capabilities: ProviderCapabilities::deepseek_v4_1_flash(),
                preserve_reasoning_content: true,
                supports_temperature: true,
                pricing: None,
                max_compaction_trigger_tokens: None,
            },
        ] {
            catalog.insert(entry);
        }
        catalog
    }

    /// 纯函数解析 `models.dev/api.json` 字符串为 [`ModelCatalog`]。
    ///
    /// 对结构缺失保持宽容降级（单个不完整条目不会破坏全局解析），仅在顶层非 JSON 对象时报错。
    pub fn from_models_dev_json(raw: &str) -> Result<Self, CoreError> {
        let root: Value = serde_json::from_str(raw).map_err(|err| CoreError::Config {
            message: format!("invalid models.dev JSON: {err}"),
        })?;
        let Some(providers) = root.as_object() else {
            return Err(CoreError::Config {
                message: "models.dev root payload must be a JSON object".to_owned(),
            });
        };

        let mut catalog = Self::default();
        for (provider_key, provider_val) in providers {
            let Some(provider_obj) = provider_val.as_object() else {
                continue;
            };
            let provider_id = provider_key.trim().to_ascii_lowercase();
            let base_url = provider_obj
                .get("api")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let npm = provider_obj
                .get("npm")
                .and_then(Value::as_str)
                .unwrap_or("");
            let env_vars: Vec<String> = provider_obj
                .get("env")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();

            let Some(models_obj) = provider_obj.get("models").and_then(Value::as_object) else {
                continue;
            };
            for (model_id, model_val) in models_obj {
                if let Some(model_obj) = model_val.as_object() {
                    let entry = parse_models_dev_entry(
                        &provider_id,
                        base_url.as_deref(),
                        npm,
                        &env_vars,
                        model_id,
                        model_obj,
                    );
                    catalog.insert(entry);
                }
            }
        }

        Ok(catalog)
    }

    /// 将另一份目录覆盖合并到当前目录中，同时保留现有条目里独有的成本保护阈值或默认 URL。
    pub fn merge_overlay(&mut self, overlay: Self) {
        for (key, mut incoming) in overlay.entries {
            if let Some(existing) = self.entries.get(&key) {
                if incoming.base_url.is_none() {
                    incoming.base_url.clone_from(&existing.base_url);
                }
                if incoming.max_compaction_trigger_tokens.is_none() {
                    incoming.max_compaction_trigger_tokens = existing.max_compaction_trigger_tokens;
                }
                if incoming.env_vars.is_empty() {
                    incoming.env_vars.clone_from(&existing.env_vars);
                }
            }
            self.entries.insert(key, incoming);
        }
    }

    /// 向目录中写入或替换一条模型元数据。
    pub fn insert(&mut self, mut entry: CatalogModelEntry) {
        entry.provider_id = entry.provider_id.trim().to_ascii_lowercase();
        self.entries
            .insert((entry.provider_id.clone(), entry.model_id.clone()), entry);
    }

    /// 按可选提供商线索与模型 ID 确定性查找模型配置。
    ///
    /// - 当提供 `provider_hint` 时精确匹配 `(provider_hint, model_id)`；
    /// - 当未提供时优先检索主流直连提供商（`anthropic` / `openai` / `deepseek`），再检索其余聚合商，
    ///   并支持 `"provider/model"` 斜杠前缀语法。
    pub fn lookup(
        &self,
        provider_hint: Option<&str>,
        model_id: &str,
    ) -> Option<&CatalogModelEntry> {
        if let Some(provider) = provider_hint {
            return self
                .entries
                .get(&(provider.trim().to_ascii_lowercase(), model_id.to_owned()));
        }

        for canonical in ["anthropic", "openai", "deepseek"] {
            if let Some(found) = self
                .entries
                .get(&(canonical.to_owned(), model_id.to_owned()))
            {
                return Some(found);
            }
        }

        if let Some(found) = self
            .entries
            .iter()
            .find_map(|((_, m), entry)| (m == model_id).then_some(entry))
        {
            return Some(found);
        }

        if let Some((prefix_prov, rest_model)) = model_id.split_once('/') {
            return self.entries.get(&(
                prefix_prov.trim().to_ascii_lowercase(),
                rest_model.to_owned(),
            ));
        }

        None
    }

    /// 按提供商可选过滤条件返回有序目录条目切片。
    pub fn list_entries(&self, provider_filter: Option<&str>) -> Vec<&CatalogModelEntry> {
        let normalized_filter = provider_filter.map(|p| p.trim().to_ascii_lowercase());
        self.entries
            .values()
            .filter(|entry| {
                normalized_filter
                    .as_ref()
                    .is_none_or(|p| &entry.provider_id == p)
            })
            .collect()
    }

    /// 目录中的模型条目总数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 目录是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 显式发起 HTTP GET 从 `https://models.dev/api.json` 拉取最新模型目录原文。
pub async fn fetch_models_dev_json(timeout: Duration) -> Result<String, CoreError> {
    let client = reqwest::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .user_agent(concat!("medal/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| CoreError::Config {
            message: format!("failed to build HTTP client: {err}"),
        })?;
    let resp = client
        .get(MODELS_DEV_API_URL)
        .send()
        .await
        .map_err(|err| CoreError::Config {
            message: format!("failed to fetch {MODELS_DEV_API_URL}: {err}"),
        })?;

    if !resp.status().is_success() {
        return Err(CoreError::Config {
            message: format!(
                "failed to fetch {MODELS_DEV_API_URL}: HTTP {}",
                resp.status()
            ),
        });
    }

    read_bounded_text_strict(resp, MAX_MODELS_DEV_BODY_BYTES, MODELS_DEV_API_URL).await
}

/// 构造 [`ModelProvider`] 时的扩展选项：支持企业网络配置、共享连接池复用与无密钥内网网关。
#[derive(Debug, Clone, Default)]
pub struct ProviderBuildOptions {
    /// 是否允许非回环自定义网关无 API Key 运行。
    pub allow_keyless: bool,
    /// 超时、额外请求头、可选 API 版本、私有 CA 与代理配置。
    pub http: HttpClientConfig,
    /// 可选共享 [`reqwest::Client`] 实例（用于跨模型/子代理复用底层 HTTP 连接池）。
    pub shared_client: Option<reqwest::Client>,
}

impl ProviderBuildOptions {
    /// 创建默认构造选项。
    pub fn new() -> Self {
        Self::default()
    }

    /// 链式设置是否允许无密钥运行。
    #[must_use]
    pub const fn with_allow_keyless(mut self, allow: bool) -> Self {
        self.allow_keyless = allow;
        self
    }

    /// 链式设置企业网络与超时配置。
    #[must_use]
    pub fn with_http_config(mut self, http: HttpClientConfig) -> Self {
        self.http = http;
        self
    }

    /// 链式注入共享 [`reqwest::Client`] 连接池。
    #[must_use]
    pub fn with_shared_client(mut self, client: reqwest::Client) -> Self {
        self.shared_client = Some(client);
        self
    }
}

/// 判断模型在 OpenAI Chat Completions 协议下是否应启用现代方言（`max_completion_tokens` + `developer` 角色）。
pub(crate) fn uses_openai_modern_chat_dialect(
    provider_id: &str,
    model_id: &str,
    supports_thinking: bool,
) -> bool {
    let prov = provider_id.trim().to_ascii_lowercase();
    let lower = model_id.trim().to_ascii_lowercase();
    let is_openai = prov == "openai" || lower.starts_with("openai/");
    if !is_openai {
        return false;
    }
    let bare = lower.strip_prefix("openai/").unwrap_or(&lower);
    supports_thinking
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
        || bare.starts_with("gpt-5")
        || bare.starts_with("gpt-6")
}

/// 根据 [`CatalogModelEntry`] 与运行时覆盖项构造对应的 [`ModelProvider`] 实例。
pub fn build_provider_from_catalog_entry(
    entry: &CatalogModelEntry,
    api_key: Option<String>,
    base_url_override: Option<String>,
) -> Result<Arc<dyn ModelProvider>, CoreError> {
    build_provider_from_catalog_entry_with_keyless(entry, api_key, base_url_override, false)
}

/// 同 [`build_provider_from_catalog_entry`]，允许调用方传入已校验的 `allow_keyless` 标志
/// （用于非回环内网自定义网关，避免上游覆写 `entry.base_url` 后误拒合法无密钥网关）。
pub fn build_provider_from_catalog_entry_with_keyless(
    entry: &CatalogModelEntry,
    api_key: Option<String>,
    base_url_override: Option<String>,
    allow_keyless: bool,
) -> Result<Arc<dyn ModelProvider>, CoreError> {
    build_provider_from_catalog_entry_with_options(
        entry,
        api_key,
        base_url_override,
        ProviderBuildOptions::new().with_allow_keyless(allow_keyless),
    )
}

/// 同 [`build_provider_from_catalog_entry`]，额外支持传入 [`ProviderBuildOptions`]
/// （企业 CA/代理/透传头/超时/API 版本以及跨子代理共享 [`reqwest::Client`] 连接池）。
#[allow(clippy::too_many_lines)]
pub fn build_provider_from_catalog_entry_with_options(
    entry: &CatalogModelEntry,
    api_key: Option<String>,
    base_url_override: Option<String>,
    options: ProviderBuildOptions,
) -> Result<Arc<dyn ModelProvider>, CoreError> {
    // CLI 也会传入目录中的默认地址，只有实际覆写为与目录/内置不同的网关时才允许无密钥运行。
    let expected_base = entry
        .base_url
        .as_deref()
        .or_else(|| default_base_url_for_provider(&entry.provider_id));
    let has_custom_base = base_url_override.as_deref().is_some_and(|url| {
        expected_base.map(|b| b.trim_end_matches('/')) != Some(url.trim_end_matches('/'))
    });
    let base_url = base_url_override
        .or_else(|| entry.base_url.clone())
        .or_else(|| default_base_url_for_provider(&entry.provider_id).map(str::to_owned))
        .ok_or_else(|| CoreError::Config {
            message: format!(
                "provider '{}' requires an explicit base_url",
                entry.provider_id
            ),
        })?;
    let cleaned_key = api_key.filter(|k| !k.trim().is_empty());
    let keyless_ok =
        options.allow_keyless || has_custom_base || crate::http::is_loopback_base_url(&base_url);

    match entry.protocol {
        WireProtocol::AnthropicMessages => {
            let key = cleaned_key.ok_or_else(|| CoreError::Config {
                message: format!(
                    "model '{}/{}' requires an API key",
                    entry.provider_id, entry.model_id
                ),
            })?;
            let mut cfg = if entry.provider_id == "deepseek"
                || crate::http::is_deepseek_base_url(&base_url)
            {
                AnthropicConfig::deepseek_anthropic(key)
            } else {
                AnthropicConfig::new(key)
            }
            .with_base_url(base_url)
            .with_http_config(&options.http);
            cfg.capabilities = entry.capabilities.clone();
            let provider = match options.shared_client {
                Some(client) => AnthropicProvider::with_client(cfg, client)?,
                None => AnthropicProvider::new(cfg)?,
            };
            Ok(Arc::new(provider))
        }
        WireProtocol::OpenAiResponses => {
            if !keyless_ok && cleaned_key.is_none() {
                return Err(CoreError::Config {
                    message: format!(
                        "model '{}/{}' requires an OpenAI API key",
                        entry.provider_id, entry.model_id
                    ),
                });
            }
            let mut cfg = OpenAiResponsesConfig::new(cleaned_key.unwrap_or_default())
                .with_base_url(base_url)
                .with_omit_temperature(
                    !entry.supports_temperature || entry.capabilities.supports_thinking,
                )
                .with_http_config(&options.http);
            cfg.api_key = if cfg.api_key.as_deref().is_some_and(str::is_empty) {
                None
            } else {
                cfg.api_key
            };
            cfg.capabilities = entry.capabilities.clone();
            let provider = match options.shared_client {
                Some(client) => OpenAiResponsesProvider::with_client(cfg, client)?,
                None => OpenAiResponsesProvider::new(cfg)?,
            };
            Ok(Arc::new(provider))
        }
        WireProtocol::OpenAiChat => {
            build_openai_chat_provider(entry, cleaned_key, base_url, keyless_ok, options)
        }
        WireProtocol::GoogleGemini => {
            let key = cleaned_key.ok_or_else(|| CoreError::Config {
                message: format!(
                    "model '{}/{}' requires a Gemini API key",
                    entry.provider_id, entry.model_id
                ),
            })?;
            let mut cfg = GeminiConfig::new(key)
                .with_base_url(base_url)
                .with_http_config(&options.http);
            cfg.capabilities = entry.capabilities.clone();
            let provider = match options.shared_client {
                Some(client) => GeminiProvider::with_client(cfg, client)?,
                None => GeminiProvider::new(cfg)?,
            };
            Ok(Arc::new(provider))
        }
        WireProtocol::AwsBedrock => {
            let region = std::env::var("AWS_REGION")
                .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|_| "us-east-1".to_owned());
            let mut cfg = BedrockConfig::from_env(region);
            if has_custom_base {
                cfg = cfg.with_endpoint(base_url);
            }
            cfg.capabilities = entry.capabilities.clone();
            Ok(Arc::new(BedrockProvider::new(cfg)?))
        }
        WireProtocol::GoogleVertex => {
            let project = std::env::var("GOOGLE_CLOUD_PROJECT")
                .or_else(|_| std::env::var("VERTEX_PROJECT_ID"))
                .unwrap_or_default();
            let location = std::env::var("GOOGLE_CLOUD_LOCATION")
                .or_else(|_| std::env::var("VERTEX_LOCATION"))
                .unwrap_or_else(|_| "us-central1".to_owned());
            let mut cfg = VertexConfig::new(project, location);
            cfg.capabilities = entry.capabilities.clone();
            Ok(Arc::new(VertexProvider::new(cfg)?))
        }
        WireProtocol::AzureOpenAi => {
            let key = cleaned_key.ok_or_else(|| CoreError::Config {
                message: format!(
                    "model '{}/{}' requires an Azure OpenAI API key",
                    entry.provider_id, entry.model_id
                ),
            })?;
            let mut cfg = AzureOpenAiConfig::with_api_key(base_url, key);
            cfg.capabilities = entry.capabilities.clone();
            Ok(Arc::new(AzureOpenAiProvider::new(cfg)?))
        }
        WireProtocol::OllamaNative => {
            let mut cfg = OllamaConfig::default().with_base_url(base_url);
            cfg.capabilities = entry.capabilities.clone();
            Ok(Arc::new(OllamaProvider::new(cfg)?))
        }
    }
}

fn build_openai_chat_provider(
    entry: &CatalogModelEntry,
    cleaned_key: Option<String>,
    base_url: String,
    keyless_ok: bool,
    options: ProviderBuildOptions,
) -> Result<Arc<dyn ModelProvider>, CoreError> {
    if !keyless_ok && cleaned_key.is_none() {
        return Err(CoreError::Config {
            message: format!(
                "model '{}/{}' requires an API key",
                entry.provider_id, entry.model_id
            ),
        });
    }
    // 代理地址和鉴权方式不应改变 DeepSeek 的线协议方言。
    let mut cfg = match cleaned_key {
        Some(key) if entry.provider_id == "deepseek" => OpenAiConfig::deepseek(key),
        Some(key) => OpenAiConfig::new(key),
        None => OpenAiConfig::local(&base_url),
    }
    .with_base_url(base_url)
    .with_http_config(&options.http);

    if uses_openai_modern_chat_dialect(
        &entry.provider_id,
        &entry.model_id,
        entry.capabilities.supports_thinking,
    ) {
        cfg.max_tokens_field = MaxTokensField::MaxCompletionTokens;
        cfg.system_role = SystemRole::Developer;
    }
    cfg.reasoning_style = if !entry.capabilities.supports_thinking {
        ChatReasoningStyle::None
    } else if entry.provider_id == "deepseek" {
        ChatReasoningStyle::DeepSeekThinking
    } else {
        ChatReasoningStyle::ReasoningEffort
    };
    cfg.reasoning_history = if entry.preserve_reasoning_content {
        ReasoningHistoryPolicy::PreserveReasoningContent
    } else {
        ReasoningHistoryPolicy::Drop
    };
    cfg.temperature_policy = if entry.supports_temperature {
        TemperaturePolicy::OmitWhenReasoning
    } else {
        TemperaturePolicy::AlwaysOmit
    };
    cfg.capabilities = entry.capabilities.clone();
    let provider = match options.shared_client {
        Some(client) => OpenAiProvider::with_client(cfg, client)?,
        None => OpenAiProvider::new(cfg)?,
    };
    Ok(Arc::new(provider))
}

fn parse_models_dev_entry(
    provider_id: &str,
    provider_base_url: Option<&str>,
    npm: &str,
    env_vars: &[String],
    model_id: &str,
    model_obj: &serde_json::Map<String, Value>,
) -> CatalogModelEntry {
    let display_name = model_obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(model_id)
        .to_owned();

    let limit = model_obj.get("limit").and_then(Value::as_object);
    let context_window = limit
        .and_then(|l| l.get("context"))
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(200_000);
    let max_output_tokens = limit
        .and_then(|l| l.get("output"))
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(8_192);

    let supports_thinking = model_obj
        .get("reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_tool_use = model_obj
        .get("tool_call")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let supports_temperature = model_obj
        .get("temperature")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let pricing = parse_pricing(model_obj.get("cost"));
    let supports_prompt_cache = pricing
        .as_ref()
        .is_some_and(|p| p.cache_read_per_mtok.is_some() || p.cache_write_per_mtok.is_some())
        || matches!(provider_id, "anthropic" | "openai" | "deepseek");

    let interleaved_reasoning_content = match model_obj.get("interleaved") {
        Some(Value::Object(obj)) => {
            obj.get("field").and_then(Value::as_str) == Some("reasoning_content")
        }
        Some(Value::Bool(true)) => provider_id == "deepseek",
        _ => false,
    };
    let preserve_reasoning_content =
        interleaved_reasoning_content || (provider_id == "deepseek" && supports_thinking);

    let protocol = infer_wire_protocol(provider_id, npm, model_id);
    let resolved_base_url = provider_base_url
        .map(str::to_owned)
        .or_else(|| default_base_url_for_provider(provider_id).map(str::to_owned));

    CatalogModelEntry {
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        display_name,
        protocol,
        base_url: resolved_base_url,
        env_vars: env_vars.to_vec(),
        capabilities: ProviderCapabilities {
            context_window,
            max_output_tokens,
            supports_thinking,
            supports_prompt_cache,
            supports_tool_use,
        },
        preserve_reasoning_content,
        supports_temperature,
        pricing,
        max_compaction_trigger_tokens: (model_id == "gpt-6.3-astra").then_some(240_000),
    }
}

fn parse_pricing(cost_val: Option<&Value>) -> Option<ModelPricing> {
    let obj = cost_val?.as_object()?;
    let input_per_mtok = obj.get("input").and_then(Value::as_f64)?;
    let output_per_mtok = obj.get("output").and_then(Value::as_f64)?;
    Some(ModelPricing {
        input_per_mtok,
        output_per_mtok,
        cache_read_per_mtok: obj.get("cache_read").and_then(Value::as_f64),
        cache_write_per_mtok: obj.get("cache_write").and_then(Value::as_f64),
    })
}

fn infer_wire_protocol(provider_id: &str, npm: &str, model_id: &str) -> WireProtocol {
    if provider_id == "anthropic" || npm.contains("anthropic") {
        WireProtocol::AnthropicMessages
    } else if provider_id == "google" || provider_id == "gemini" || npm == "@ai-sdk/google" {
        WireProtocol::GoogleGemini
    } else if provider_id == "google-vertex"
        || provider_id == "vertex"
        || npm.contains("google-vertex")
    {
        WireProtocol::GoogleVertex
    } else if provider_id == "amazon-bedrock"
        || provider_id == "bedrock"
        || npm.contains("amazon-bedrock")
    {
        WireProtocol::AwsBedrock
    } else if provider_id == "azure" || npm == "@ai-sdk/azure" {
        WireProtocol::AzureOpenAi
    } else if provider_id == "ollama" {
        WireProtocol::OllamaNative
    } else if provider_id == "openai" || npm == "@ai-sdk/openai" {
        let lower = model_id.to_ascii_lowercase();
        if lower.starts_with("gpt-6")
            || lower.starts_with("gpt-5")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.contains("codex")
        {
            WireProtocol::OpenAiResponses
        } else {
            WireProtocol::OpenAiChat
        }
    } else {
        WireProtocol::OpenAiChat
    }
}

fn default_base_url_for_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "anthropic" => Some("https://api.anthropic.com"),
        "openai" => Some("https://api.openai.com/v1"),
        "deepseek" => Some("https://api.deepseek.com"),
        "google" | "gemini" => Some(DEFAULT_GEMINI_BASE_URL),
        "amazon-bedrock" | "bedrock" => Some("https://bedrock-runtime.us-east-1.amazonaws.com"),
        "google-vertex" | "vertex" => Some("https://us-central1-aiplatform.googleapis.com"),
        "ollama" => Some(DEFAULT_OLLAMA_BASE_URL),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MODELS_DEV_JSON: &str = r#"{
        "anthropic": {
            "id": "anthropic",
            "npm": "@ai-sdk/anthropic",
            "env": ["ANTHROPIC_API_KEY"],
            "models": {
                "claude-opus-5-6": {
                    "name": "Claude Opus 5.6",
                    "reasoning": true,
                    "tool_call": true,
                    "temperature": false,
                    "limit": { "context": 1000000, "output": 128000 },
                    "cost": { "input": 4, "output": 20, "cache_read": 0.2, "cache_write": 5 }
                }
            }
        },
        "openai": {
            "id": "openai",
            "npm": "@ai-sdk/openai",
            "env": ["OPENAI_API_KEY"],
            "models": {
                "gpt-6.3-astra": {
                    "name": "GPT-6.3 Astra",
                    "reasoning": true,
                    "tool_call": true,
                    "temperature": false,
                    "limit": { "context": 1050000, "output": 128000 },
                    "cost": { "input": 8, "output": 40, "cache_read": 0.4, "cache_write": 10 }
                }
            }
        },
        "deepseek": {
            "id": "deepseek",
            "api": "https://api.deepseek.com",
            "npm": "@ai-sdk/openai-compatible",
            "env": ["DEEPSEEK_API_KEY"],
            "models": {
                "deepseek-flash": {
                    "name": "DeepSeek V4.1 Flash",
                    "reasoning": true,
                    "tool_call": true,
                    "temperature": true,
                    "interleaved": { "field": "reasoning_content" },
                    "limit": { "context": 1000000, "output": 65536 },
                    "cost": { "input": 0.5, "output": 2.0, "cache_read": 0.05 }
                }
            }
        },
        "openrouter": {
            "id": "openrouter",
            "api": "https://openrouter.ai/api/v1",
            "npm": "@ai-sdk/openai-compatible",
            "env": ["OPENROUTER_API_KEY"],
            "models": {
                "deepseek/deepseek-v4.1-flash-1214": {
                    "name": "DeepSeek V4.1 Flash 1214 (OpenRouter)",
                    "reasoning": true,
                    "tool_call": true,
                    "temperature": true,
                    "interleaved": { "field": "reasoning_content" },
                    "limit": { "context": 1000000, "output": 65536 },
                    "cost": { "input": 0.6, "output": 2.2 }
                }
            }
        }
    }"#;

    #[test]
    fn parses_models_dev_json_infers_dialects_and_computes_usd_cost() {
        let parsed = ModelCatalog::from_models_dev_json(SAMPLE_MODELS_DEV_JSON).unwrap();
        assert_eq!(parsed.len(), 4);

        let opus = parsed.lookup(None, "claude-opus-5-6").unwrap();
        assert_eq!(opus.protocol, WireProtocol::AnthropicMessages);
        assert_eq!(opus.capabilities.context_window, 1_000_000);
        assert!(!opus.supports_temperature);

        let astra = parsed.lookup(None, "gpt-6.3-astra").unwrap();
        assert_eq!(astra.protocol, WireProtocol::OpenAiResponses);
        assert_eq!(
            astra.recommended_budget().compaction_trigger_tokens(),
            240_000
        );

        let ds = parsed.lookup(None, "deepseek-flash").unwrap();
        assert_eq!(ds.protocol, WireProtocol::OpenAiChat);
        assert!(ds.preserve_reasoning_content);

        let or_ds = parsed
            .lookup(None, "deepseek/deepseek-v4.1-flash-1214")
            .unwrap();
        assert_eq!(or_ds.provider_id, "openrouter");
        assert!(or_ds.preserve_reasoning_content);

        let pricing = opus.pricing.unwrap();
        let usd = pricing.estimate_cost_usd(TokenUsage {
            input_tokens: 500_000,
            output_tokens: 100_000,
            cache_read_tokens: 1_000_000,
            cache_write_tokens: 200_000,
        });
        // 0.5*4 + 0.1*20 + 1*0.2 + 0.2*5 = 2.0 + 2.0 + 0.2 + 1.0 = 5.2
        assert!((usd - 5.2).abs() < 1e-9);
    }

    #[test]
    fn builtin_merge_overlay_and_slash_lookup_work_cleanly() {
        let mut catalog = ModelCatalog::builtin();
        let overlay = ModelCatalog::from_models_dev_json(SAMPLE_MODELS_DEV_JSON).unwrap();
        catalog.merge_overlay(overlay);

        assert!(catalog.lookup(None, "anthropic/claude-opus-5-6").is_some());
        let astra = catalog.lookup(Some("openai"), "gpt-6.3-astra").unwrap();
        assert_eq!(astra.max_compaction_trigger_tokens, Some(240_000));
        assert!(catalog.list_entries(Some("deepseek")).len() >= 2);
    }

    #[test]
    fn unknown_provider_without_endpoint_does_not_default_to_openai() {
        let catalog =
            ModelCatalog::from_models_dev_json(r#"{"gateway":{"models":{"model":{}}}}"#).unwrap();
        let entry = catalog.lookup(Some("gateway"), "model").unwrap();
        assert!(build_provider_from_catalog_entry(entry, Some("test".to_owned()), None).is_err());
    }

    #[test]
    fn builds_providers_from_catalog_including_keyless_local_proxy() {
        let catalog = ModelCatalog::from_models_dev_json(SAMPLE_MODELS_DEV_JSON).unwrap();
        for model in ["claude-opus-5-6", "gpt-6.3-astra", "deepseek-flash"] {
            let entry = catalog.lookup(None, model).unwrap();
            let provider =
                build_provider_from_catalog_entry(entry, Some("test-key".to_owned()), None)
                    .unwrap();
            assert_eq!(provider.capabilities(), entry.capabilities);
        }

        let ds_entry = catalog.lookup(None, "deepseek-flash").unwrap();
        let local_provider = build_provider_from_catalog_entry(
            ds_entry,
            None,
            Some("http://127.0.0.1:11434/v1".to_owned()),
        )
        .unwrap();
        assert_eq!(local_provider.capabilities(), ds_entry.capabilities);

        // 第三方目录提供商（如 openrouter）在默认端点上缺少 API Key 时不得静默跳过校验
        let or_entry = catalog
            .lookup(Some("openrouter"), "deepseek/deepseek-v4.1-flash-1214")
            .unwrap();
        assert!(
            build_provider_from_catalog_entry(
                or_entry,
                None,
                Some("https://openrouter.ai/api/v1".to_owned())
            )
            .is_err()
        );
        assert!(
            build_provider_from_catalog_entry(
                or_entry,
                Some("or-key".to_owned()),
                Some("https://openrouter.ai/api/v1".to_owned())
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn wires_openai_modern_chat_dialect_and_shared_client_options() {
        use futures::StreamExt;
        use medal_core::{CacheTtl, ModelRequest, ReasoningEffort, ThinkingConfig};
        use medal_protocol::Message;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert!(uses_openai_modern_chat_dialect("openai", "o3-mini", true));
        assert!(uses_openai_modern_chat_dialect("openai", "gpt-5", false));
        assert!(uses_openai_modern_chat_dialect(
            "openrouter",
            "openai/o4-mini",
            true
        ));
        assert!(!uses_openai_modern_chat_dialect("openai", "gpt-4o", false));
        assert!(!uses_openai_modern_chat_dialect(
            "deepseek",
            "deepseek-flash",
            true
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (head, body_str) = raw_req.split_once("\r\n\r\n").unwrap_or((&raw_req, ""));
            assert!(
                head.to_ascii_lowercase().contains("x-corp-trace: trace-42"),
                "missing extra header: {head}"
            );
            let body: Value = serde_json::from_str(body_str).unwrap();
            assert_eq!(body["messages"][0]["role"], "developer");
            assert_eq!(body["max_completion_tokens"], 512);
            assert!(body.get("max_tokens").is_none());
            assert_eq!(body["reasoning_effort"], "high");

            let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let entry = CatalogModelEntry {
            provider_id: "openai".to_owned(),
            model_id: "o3-mini".to_owned(),
            display_name: "o3-mini".to_owned(),
            protocol: WireProtocol::OpenAiChat,
            base_url: Some("https://api.openai.com/v1".to_owned()),
            env_vars: vec!["OPENAI_API_KEY".to_owned()],
            capabilities: ProviderCapabilities::default(),
            preserve_reasoning_content: false,
            supports_temperature: false,
            pricing: None,
            max_compaction_trigger_tokens: None,
        };

        let base = format!("http://{addr}/v1");
        let http_cfg = HttpClientConfig::new()
            .with_idle_timeout(Duration::from_secs(30))
            .with_extra_header("X-Corp-Trace", "trace-42");
        let shared = crate::http::build_shared_http_client(&http_cfg, Some(&base)).unwrap();
        let provider = build_provider_from_catalog_entry_with_options(
            &entry,
            Some("sk-test".to_owned()),
            Some(base),
            ProviderBuildOptions::new()
                .with_http_config(http_cfg)
                .with_shared_client(shared),
        )
        .unwrap();

        let req = ModelRequest {
            model: "o3-mini".to_owned(),
            system_prompt: "Be brief.".to_owned(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 512,
            temperature: Some(0.5),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let mut stream = provider.stream(req).await.unwrap();
        let mut saw_ok = false;
        while let Some(ev) = stream.next().await {
            if matches!(ev.unwrap(), medal_core::ModelStreamEvent::TextDelta(ref s) if s == "ok") {
                saw_ok = true;
            }
        }
        assert!(saw_ok);
    }
}
