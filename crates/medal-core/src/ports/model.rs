//! 模型接入端口（[`ModelProvider`]）及其能力画像、推理请求与流式增量事件契约。

use async_trait::async_trait;
use medal_protocol::{
    CacheTtl, Message, StopReason, ThinkingConfig, TokenUsage, ToolCallId, ToolSpec,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::BoxStream;
use crate::error::ProviderError;

/// [`ModelProvider`] 声明的静态能力画像，用于上下文预算与请求特性协商。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    /// 模型最大上下文窗口（Token）。
    pub context_window: u64,
    /// 单步最大输出 Token 上限。
    pub max_output_tokens: u64,
    /// 是否原生支持扩展推理 / Thinking 内容块。
    pub supports_thinking: bool,
    /// 是否支持显式或自动 Prompt Caching。
    pub supports_prompt_cache: bool,
    /// 是否支持结构化工具调用（Function / Tool Calling）。
    pub supports_tool_use: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            context_window: 200_000,
            max_output_tokens: 8_192,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }
}

impl ProviderCapabilities {
    /// Anthropic Claude 5.6（`claude-opus-5-6` / `claude-sonnet-5-6`）能力预设：1M 上下文、128K 输出。
    pub const fn claude_5_6() -> Self {
        Self {
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }

    /// OpenAI GPT-6.3 Astra（`gpt-6.3-astra`）能力预设：1.05M 上下文、128K 输出。
    pub const fn gpt_6_3_astra() -> Self {
        Self {
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }

    /// DeepSeek V4.1 Flash（`deepseek-flash` / `DeepSeek-V4.1-Flash-1214`）能力预设：1M 上下文、64K 输出。
    pub const fn deepseek_v4_1_flash() -> Self {
        Self {
            context_window: 1_000_000,
            max_output_tokens: 65_536,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }
}

/// 传给 [`ModelProvider::stream`] 的标准化推理请求（由 `ContextProjector` 生成）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRequest {
    /// 目标模型名称（例如 `claude-sonnet-5-6`、`gpt-6.3-astra`、`deepseek-flash`）。
    pub model: String,
    /// 保持字节级稳定的系统提示词，用于最大化命中 Prompt Cache。
    pub system_prompt: String,
    /// 从最新压缩检查点向后投影出的标准对话消息列表。
    pub messages: Vec<Message>,
    /// 按确定性字典序排列的工具规格列表（来自 `BTreeMap` 注册表）。
    pub tools: Vec<ToolSpec>,
    /// 本推理步允许生成的最大输出 Token 数。
    pub max_tokens: u32,
    /// 可选采样温度（注意：现代推理模型与 Anthropic `2026-10-21` 协议可能要求省略）。
    pub temperature: Option<f32>,
    /// 思考/推理配置。
    pub thinking: ThinkingConfig,
    /// 是否在支持的厂商协议中注入 Prompt Cache 断点标记或路由 hints。
    pub enable_prompt_cache: bool,
    /// 期望的 Prompt Cache 保留时长档位。
    pub cache_ttl: CacheTtl,
    /// 可选缓存路由键（例如基于 `session_id` 派生，用于提升 OpenAI Responses / Chat 命中率）。
    pub cache_key: Option<String>,
}

/// [`ModelProvider::stream`] 发射的标准化流式增量事件。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelStreamEvent {
    /// 助手正文增量文本片段。
    TextDelta(String),
    /// 推理思考增量文本片段。
    ThinkingDelta(String),
    /// 厂商下发的思考加密签名（如 Anthropic `signature_delta`）。
    ThinkingSignature(String),
    /// 厂商返回了脱敏隐藏的思考块。
    RedactedThinking,
    /// 模型开始输出一个新的工具调用。
    ToolCallStart {
        /// 厂商分配的工具调用 ID。
        id: ToolCallId,
        /// 目标工具名。
        name: String,
    },
    /// 进行中工具调用的增量 JSON 参数片段。
    ToolCallArgsDelta {
        /// 工具调用 ID。
        id: ToolCallId,
        /// 原始 JSON 增量碎片。
        delta: String,
    },
    /// 进行中工具调用参数流传输结束。
    ToolCallEnd {
        /// 工具调用 ID。
        id: ToolCallId,
    },
    /// 厂商上报的 Token 消耗统计（可能分片到达并在运行时累加）。
    Usage(TokenUsage),
    /// 模型本步生成完毕并携带归一化停止原因。
    Done {
        /// 停止原因。
        stop_reason: StopReason,
    },
}

/// 屏蔽不同 LLM 厂商 HTTP/SSE 差异的统一模型接入端口。
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// 返回当前 Provider / 模型的静态能力描述。
    fn capabilities(&self) -> ProviderCapabilities;

    /// 发起一次流式模型推理请求。
    ///
    /// # 取消安全契约
    /// 当调用方 `Drop` 返回的流时，具体适配器必须同步取消底层在途 HTTP 连接。
    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>;

    /// 允许重试和请求编码共享同一份不可变消息。默认兼容仅实现 stream 的第三方适配器。
    async fn stream_shared(
        &self,
        request: Arc<ModelRequest>,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.stream(Arc::unwrap_or_clone(request)).await
    }
}
