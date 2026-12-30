//! `medal` 的原生多模型接入层（Layer 2）。
//!
//! # 设计定位
//! 本 crate 基于 **3 条核心线协议 + 声明式方言配置 + 2026 模型预设**，向内实现
//! `medal_core::ModelProvider` Port Trait，避免为每个新模型单独写胶水代码：
//! - [`AnthropicProvider`]：原生对接 Anthropic Messages API（默认 `2026-10-21` + Claude 5.6
//!   Adaptive Thinking & Effort + `1h` Prompt Cache），同时兼容 `2023-06-01` 与 DeepSeek Anthropic 端点；
//! - [`OpenAiResponsesProvider`]：原生对接 OpenAI Responses API（`/v1/responses`），面向
//!   `gpt-6.3-astra` / `gpt-6.2-sol` 等新一代模型，支持 `store: false` + `reasoning.encrypted_content`
//!   无状态加密推理往返与 `prompt_cache_key` / `12h` 缓存保留；
//! - [`OpenAiProvider`]：对接 OpenAI Chat Completions 及兼容生态（DeepSeek V4.1 Flash `1214`、
//!   OpenRouter、Fireworks、Ollama、vLLM），支持 `reasoning_content` 历史回传与 `developer` 角色开关；
//! - [`preset`]：提供 `claude-opus-5-6`、`claude-sonnet-5-6`、`gpt-6.3-astra`、`deepseek-flash`
//!   等开箱即用预设与预算建议。

pub mod anthropic;
pub mod azure;
pub mod bedrock;
pub mod catalog;
pub mod credentials;
pub mod gateway;
pub mod gemini;
pub mod http;
pub mod ollama;
pub mod openai;
pub mod openai_responses;
pub mod preset;
mod sse;
pub mod unconfigured;
pub mod vertex;

pub use anthropic::{AnthropicAuth, AnthropicConfig, AnthropicProvider};
pub use azure::{AzureOpenAiConfig, AzureOpenAiProvider, DEFAULT_AZURE_API_VERSION};
pub use bedrock::{BedrockConfig, BedrockProvider, SigV4Params, sign_sigv4_headers};
pub use catalog::{
    CatalogModelEntry, MODELS_DEV_API_URL, ModelCatalog, ModelPricing, ProviderBuildOptions,
    build_provider_from_catalog_entry, build_provider_from_catalog_entry_with_keyless,
    build_provider_from_catalog_entry_with_options, fetch_models_dev_json,
};
pub use credentials::{
    AwsEnvCredential, CredentialProvider, ExpiringToken, GoogleAdcCredential,
    RefreshingBearerCredential, ResolvedCredential, StaticCredential,
};
pub use gateway::{ProbeResult, discover_gateway_model, probe_provider_connection};
pub use gemini::{DEFAULT_GEMINI_BASE_URL, GeminiConfig, GeminiProvider};
pub use http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, build_shared_http_client,
    is_local_or_lan_base_url, is_loopback_base_url,
};
pub use ollama::{
    DEFAULT_OLLAMA_BASE_URL, OllamaConfig, OllamaProvider, parse_ollama_show_capabilities,
    probe_ollama_model_capabilities,
};
pub use openai::{
    ChatReasoningStyle, MaxTokensField, OpenAiConfig, OpenAiProvider, ReasoningHistoryPolicy,
    SystemRole, TemperaturePolicy,
};
pub use openai_responses::{OpenAiResponsesConfig, OpenAiResponsesProvider};
pub use preset::{
    ModelPreset, WireProtocol, build_provider_from_preset, build_provider_from_preset_with_options,
};
pub use unconfigured::UnconfiguredProvider;
pub use vertex::{VertexConfig, VertexProvider, VertexPublisher};
