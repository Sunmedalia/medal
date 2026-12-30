//! 模型的公开协议与费用元数据，供适配器和展示层共享。

use crate::TokenUsage;
use serde::{Deserialize, Serialize};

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
