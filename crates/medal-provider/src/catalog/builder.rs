use std::sync::Arc;

use medal_core::{CoreError, ModelProvider};

use super::{CatalogModelEntry, default_base_url_for_provider};
use crate::anthropic::{AnthropicConfig, AnthropicProvider};
use crate::azure::{AzureOpenAiConfig, AzureOpenAiProvider};
use crate::bedrock::{BedrockConfig, BedrockProvider};
use crate::gemini::{GeminiConfig, GeminiProvider};
use crate::http::HttpClientConfig;
use crate::ollama::{OllamaConfig, OllamaProvider};
use crate::openai::{
    ChatReasoningStyle, MaxTokensField, OpenAiConfig, OpenAiProvider, ReasoningHistoryPolicy,
    SystemRole, TemperaturePolicy,
};
use crate::openai_responses::{OpenAiResponsesConfig, OpenAiResponsesProvider};
use crate::preset::WireProtocol;
use crate::vertex::{VertexConfig, VertexProvider};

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
