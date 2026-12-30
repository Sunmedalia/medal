//! 模型目录与定价元数据解析（兼容 `https://models.dev/api.json` 格式，Layer 2）。
//!
//! # 架构职责边界
//! - **纯数据与纯解析放在 Layer 2**：[`ModelCatalog::from_models_dev_json`] 零网络、零磁盘、
//!   100% 可离线单测；[`ModelPricing::estimate_cost_usd`] 配合 `TokenUsage` 计算每次对话开销；
//! - **缓存文件存储、TTL 与刷新时机留在 Layer 4（`medal-cli`）**：本模块提供显式调用的
//!   [`fetch_models_dev_json`] 与不可达网络时的内置兜底目录 [`ModelCatalog::builtin`]，
//!   绝不在构造函数里暗中联网或读写 `~/.medal`。

mod builder;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::time::Duration;

use medal_core::{ContextBudget, CoreError, ProviderCapabilities};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use medal_protocol::ModelPricing;

pub(crate) use self::builder::uses_openai_modern_chat_dialect;
pub use self::builder::{
    ProviderBuildOptions, build_provider_from_catalog_entry,
    build_provider_from_catalog_entry_with_keyless, build_provider_from_catalog_entry_with_options,
};
use crate::gemini::DEFAULT_GEMINI_BASE_URL;
use crate::http::{MAX_MODELS_DEV_BODY_BYTES, read_bounded_text_strict};
use crate::ollama::DEFAULT_OLLAMA_BASE_URL;
use crate::preset::WireProtocol;

/// `models.dev` 官方公开模型目录 JSON 地址。
pub const MODELS_DEV_API_URL: &str = "https://models.dev/api.json";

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
