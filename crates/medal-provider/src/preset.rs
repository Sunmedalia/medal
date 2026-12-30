//! 2026 主流模型家族的声明式预设目录（[`ModelPreset`]）与一站式工厂。
//!
//! # 设计意图
//! 上游模型迭代速度远高于代码重构节奏。本模块把“线协议选型 + 推荐上下文预算 + 默认推理配置”
//! 封装为纯数据驱动的 [`ModelPreset`]：
//! - 新增或切换官方旗舰（`claude-opus-5-6`、`claude-sonnet-5-6`、`gpt-6.3-astra`、
//!   `deepseek-flash` 等）只需调整数据条目或覆盖方言字段，无需修改底层编排逻辑；
//! - 为具备阶梯定价拐点的模型（如 `gpt-6.3-astra` 的 `272K` 翻倍输入费率）内建保守的
//!   `max_compaction_trigger_tokens`（`240K`），在成本翻倍前自动触发无损上下文压缩。

use std::sync::Arc;

use medal_core::{
    ContextBudget, CoreError, ModelProvider, ProviderCapabilities, ReasoningEffort, ThinkingConfig,
};
use serde::{Deserialize, Serialize};

use crate::anthropic::{AnthropicConfig, AnthropicProvider};
use crate::azure::{AzureOpenAiConfig, AzureOpenAiProvider};
use crate::bedrock::{BedrockConfig, BedrockProvider};
use crate::catalog::{ProviderBuildOptions, uses_openai_modern_chat_dialect};
use crate::gemini::{DEFAULT_GEMINI_BASE_URL, GeminiConfig, GeminiProvider};
use crate::ollama::{DEFAULT_OLLAMA_BASE_URL, OllamaConfig, OllamaProvider};
use crate::openai::{MaxTokensField, OpenAiConfig, OpenAiProvider, SystemRole};
use crate::openai_responses::{OpenAiResponsesConfig, OpenAiResponsesProvider};
use crate::vertex::{VertexConfig, VertexProvider};

/// 底层承载模型的 LLM 线协议分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    /// Anthropic Messages API（`/v1/messages`）。
    AnthropicMessages,
    /// OpenAI Responses API（`/v1/responses`）。
    OpenAiResponses,
    /// OpenAI Chat Completions 及兼容生态（`/v1/chat/completions`）。
    OpenAiChat,
    /// 原生 Google Gemini API（`streamGenerateContent?alt=sse`，支持 `thoughtSignature` 与缓存）。
    GoogleGemini,
    /// 原生 AWS Bedrock Converse Stream API（AWS SigV4 签名 + 二进制 EventStream）。
    AwsBedrock,
    /// 原生 Google Cloud Vertex AI（Google ADC 短期令牌 + Gemini / Claude on Vertex）。
    GoogleVertex,
    /// 原生 Azure OpenAI Service（Deployment 路由 + `api-key` / Entra ID）。
    AzureOpenAi,
    /// 原生 Ollama API（`/api/chat` NDJSON + `options.num_ctx` + `/api/show` 自动探测窗口）。
    OllamaNative,
}

/// 将模型 ID、线协议、能力画像、成本敏感预算与默认思考配置捆绑的声明式预设。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPreset {
    /// 厂商官方标准模型 ID。
    pub id: &'static str,
    /// 驱动该模型应选用的线协议家族。
    pub protocol: WireProtocol,
    /// 默认官方 API Base URL。
    pub default_base_url: &'static str,
    /// 上下文窗口与特性支持能力描述。
    pub capabilities: ProviderCapabilities,
    /// 推荐给运行时的上下文容量与压缩触发阈值。
    pub recommended_budget: ContextBudget,
    /// 推荐默认推理深度与展示策略。
    pub default_thinking: ThinkingConfig,
}

impl ModelPreset {
    /// Anthropic `claude-opus-5-6`（1M 上下文 / 128K 输出 / Adaptive Thinking 默认 `high`）。
    pub const fn claude_opus_5_6() -> Self {
        Self {
            id: "claude-opus-5-6",
            protocol: WireProtocol::AnthropicMessages,
            default_base_url: "https://api.anthropic.com",
            capabilities: ProviderCapabilities::claude_5_6(),
            recommended_budget: ContextBudget {
                context_window: 1_000_000,
                reserve_output_tokens: 32_000,
                compaction_threshold_percent: 80,
                max_compaction_trigger_tokens: None,
            },
            default_thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
        }
    }

    /// Anthropic `claude-sonnet-5-6`（1M 上下文 / 128K 输出 / Adaptive Thinking 默认 `medium`）。
    pub const fn claude_sonnet_5_6() -> Self {
        Self {
            id: "claude-sonnet-5-6",
            protocol: WireProtocol::AnthropicMessages,
            default_base_url: "https://api.anthropic.com",
            capabilities: ProviderCapabilities::claude_5_6(),
            recommended_budget: ContextBudget {
                context_window: 1_000_000,
                reserve_output_tokens: 32_000,
                compaction_threshold_percent: 80,
                max_compaction_trigger_tokens: None,
            },
            default_thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
        }
    }

    /// OpenAI `gpt-6.3-astra`（Responses API / 1.05M 窗口 / 自动将压缩门槛压在 240K 避免跨越 272K 翻倍阶梯价）。
    pub const fn gpt_6_3_astra() -> Self {
        Self {
            id: "gpt-6.3-astra",
            protocol: WireProtocol::OpenAiResponses,
            default_base_url: "https://api.openai.com/v1",
            capabilities: ProviderCapabilities::gpt_6_3_astra(),
            recommended_budget: ContextBudget {
                context_window: 1_050_000,
                reserve_output_tokens: 32_000,
                compaction_threshold_percent: 80,
                // 设计意图：GPT-6.3 Astra 输入超过 272K 会触发整单双倍阶梯定价，设在 240K 提前压缩省成本。
                max_compaction_trigger_tokens: Some(240_000),
            },
            default_thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
        }
    }

    /// DeepSeek V4.1 Flash 1214（官方主 ID `deepseek-flash` / 1M 窗口 / Chat Completions 保留 `reasoning_content`）。
    pub const fn deepseek_v4_1_flash() -> Self {
        Self {
            id: "deepseek-flash",
            protocol: WireProtocol::OpenAiChat,
            default_base_url: "https://api.deepseek.com",
            capabilities: ProviderCapabilities::deepseek_v4_1_flash(),
            recommended_budget: ContextBudget {
                context_window: 1_000_000,
                reserve_output_tokens: 32_000,
                compaction_threshold_percent: 80,
                max_compaction_trigger_tokens: None,
            },
            default_thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
        }
    }

    /// 根据模型 ID 或常见聚合商别名查找内置 [`ModelPreset`]。
    pub fn from_model_id(model: &str) -> Option<Self> {
        let normalized = model.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "claude-opus-5-6" | "opus-5-6" => Some(Self::claude_opus_5_6()),
            "claude-sonnet-5-6" | "sonnet-5-6" => Some(Self::claude_sonnet_5_6()),
            "gpt-6.3-astra" => Some(Self::gpt_6_3_astra()),
            "deepseek-flash"
            | "deepseek-v4.1-flash"
            | "deepseek-v4.1-flash-1214"
            | "deepseek/deepseek-v4.1-flash-1214" => Some(Self::deepseek_v4_1_flash()),
            "deepseek-v4-pro" | "deepseek/deepseek-v4-pro" => Some(Self {
                id: "deepseek-v4-pro",
                ..Self::deepseek_v4_1_flash()
            }),
            _ => None,
        }
    }
}

/// 根据 [`ModelPreset`]、可选 API Key 与可选 Base URL 覆盖一键装配 [`ModelProvider`] 实例。
pub fn build_provider_from_preset(
    preset: &ModelPreset,
    api_key: Option<String>,
    base_url_override: Option<String>,
) -> Result<Arc<dyn ModelProvider>, CoreError> {
    build_provider_from_preset_with_options(
        preset,
        api_key,
        base_url_override,
        ProviderBuildOptions::default(),
    )
}

/// 同 [`build_provider_from_preset`]，支持传入 [`ProviderBuildOptions`] 复用共享连接池与企业网络配置。
#[allow(clippy::too_many_lines)]
pub fn build_provider_from_preset_with_options(
    preset: &ModelPreset,
    api_key: Option<String>,
    base_url_override: Option<String>,
    options: ProviderBuildOptions,
) -> Result<Arc<dyn ModelProvider>, CoreError> {
    let base_url = base_url_override.unwrap_or_else(|| preset.default_base_url.to_owned());

    match preset.protocol {
        WireProtocol::AnthropicMessages => {
            let key =
                api_key
                    .filter(|k| !k.trim().is_empty())
                    .ok_or_else(|| CoreError::Config {
                        message: format!("preset '{}' requires an Anthropic api_key", preset.id),
                    })?;
            let mut cfg = AnthropicConfig::new(key)
                .with_base_url(base_url)
                .with_http_config(&options.http);
            cfg.capabilities = preset.capabilities.clone();
            let provider = match options.shared_client {
                Some(client) => AnthropicProvider::with_client(cfg, client)?,
                None => AnthropicProvider::new(cfg)?,
            };
            Ok(Arc::new(provider))
        }
        WireProtocol::OpenAiResponses => {
            let key =
                api_key
                    .filter(|k| !k.trim().is_empty())
                    .ok_or_else(|| CoreError::Config {
                        message: format!("preset '{}' requires an OpenAI api_key", preset.id),
                    })?;
            let mut cfg = OpenAiResponsesConfig::new(key)
                .with_base_url(base_url)
                .with_http_config(&options.http);
            cfg.capabilities = preset.capabilities.clone();
            let provider = match options.shared_client {
                Some(client) => OpenAiResponsesProvider::with_client(cfg, client)?,
                None => OpenAiResponsesProvider::new(cfg)?,
            };
            Ok(Arc::new(provider))
        }
        WireProtocol::OpenAiChat => {
            let key =
                api_key
                    .filter(|k| !k.trim().is_empty())
                    .ok_or_else(|| CoreError::Config {
                        message: format!("preset '{}' requires an API key", preset.id),
                    })?;
            let mut cfg = if preset.default_base_url.contains("deepseek.com") {
                OpenAiConfig::deepseek(key)
            } else {
                OpenAiConfig::new(key)
            }
            .with_base_url(base_url)
            .with_http_config(&options.http);
            let inferred_provider =
                if crate::http::is_openai_official_base_url(preset.default_base_url) {
                    "openai"
                } else {
                    ""
                };
            if uses_openai_modern_chat_dialect(
                inferred_provider,
                preset.id,
                preset.capabilities.supports_thinking,
            ) {
                cfg.max_tokens_field = MaxTokensField::MaxCompletionTokens;
                cfg.system_role = SystemRole::Developer;
            }
            cfg.capabilities = preset.capabilities.clone();
            let provider = match options.shared_client {
                Some(client) => OpenAiProvider::with_client(cfg, client)?,
                None => OpenAiProvider::new(cfg)?,
            };
            Ok(Arc::new(provider))
        }
        WireProtocol::GoogleGemini => {
            let key =
                api_key
                    .filter(|k| !k.trim().is_empty())
                    .ok_or_else(|| CoreError::Config {
                        message: format!("preset '{}' requires a Gemini API key", preset.id),
                    })?;
            let mut cfg = GeminiConfig::new(key)
                .with_base_url(base_url)
                .with_http_config(&options.http);
            cfg.capabilities = preset.capabilities.clone();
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
            if !base_url.trim().is_empty() && base_url != preset.default_base_url {
                cfg = cfg.with_endpoint(base_url);
            }
            cfg.capabilities = preset.capabilities.clone();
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
            cfg.capabilities = preset.capabilities.clone();
            Ok(Arc::new(VertexProvider::new(cfg)?))
        }
        WireProtocol::AzureOpenAi => {
            let key =
                api_key
                    .filter(|k| !k.trim().is_empty())
                    .ok_or_else(|| CoreError::Config {
                        message: format!("preset '{}' requires an Azure OpenAI API key", preset.id),
                    })?;
            let mut cfg = AzureOpenAiConfig::with_api_key(base_url, key);
            cfg.capabilities = preset.capabilities.clone();
            Ok(Arc::new(AzureOpenAiProvider::new(cfg)?))
        }
        WireProtocol::OllamaNative => {
            let target = if base_url.trim().is_empty() {
                DEFAULT_OLLAMA_BASE_URL.to_owned()
            } else {
                base_url
            };
            let mut cfg = OllamaConfig::default().with_base_url(target);
            cfg.capabilities = preset.capabilities.clone();
            Ok(Arc::new(OllamaProvider::new(cfg)?))
        }
    }
}

#[allow(dead_code)]
fn _keep_gemini_const_used() -> &'static str {
    DEFAULT_GEMINI_BASE_URL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_2026_presets_and_enforces_astra_cost_cliff_cap() {
        let opus = ModelPreset::from_model_id("claude-opus-5-6").unwrap();
        assert_eq!(opus.protocol, WireProtocol::AnthropicMessages);
        assert_eq!(opus.capabilities.context_window, 1_000_000);
        assert_eq!(opus.capabilities.max_output_tokens, 128_000);

        let sonnet = ModelPreset::from_model_id("claude-sonnet-5-6").unwrap();
        assert_eq!(sonnet.protocol, WireProtocol::AnthropicMessages);
        assert_eq!(
            sonnet.default_thinking.effort,
            Some(ReasoningEffort::Medium)
        );

        let astra = ModelPreset::from_model_id("gpt-6.3-astra").unwrap();
        assert_eq!(astra.protocol, WireProtocol::OpenAiResponses);
        assert_eq!(astra.capabilities.context_window, 1_050_000);
        assert_eq!(
            astra.recommended_budget.compaction_trigger_tokens(),
            240_000
        );

        let ds = ModelPreset::from_model_id("deepseek/deepseek-v4.1-flash-1214").unwrap();
        assert_eq!(ds.id, "deepseek-flash");
        assert_eq!(ds.protocol, WireProtocol::OpenAiChat);
        assert_eq!(ds.capabilities.context_window, 1_000_000);

        assert!(ModelPreset::from_model_id("unknown-model").is_none());
    }

    #[test]
    fn builds_providers_from_all_four_flagship_presets() {
        for preset in [
            ModelPreset::claude_opus_5_6(),
            ModelPreset::claude_sonnet_5_6(),
            ModelPreset::gpt_6_3_astra(),
            ModelPreset::deepseek_v4_1_flash(),
        ] {
            let provider =
                build_provider_from_preset(&preset, Some("test-key".to_owned()), None).unwrap();
            assert_eq!(provider.capabilities(), preset.capabilities);

            assert!(build_provider_from_preset(&preset, None, None).is_err());
        }
    }
}
