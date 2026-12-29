//! 跨厂商统一的扩展推理/思考模式与 Prompt Cache 保留策略配置（纯协议层）。

use serde::{Deserialize, Serialize};

/// 跨厂商统一对齐的五档推理深度档位（Claude 5.6 与 GPT-6.3 Astra 共同使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// 低强度：优先响应延迟，简单问题可跳过或极少思考。
    Low,
    /// 中等强度：当前主力旗舰模型的默认平衡档。
    Medium,
    /// 高强度：适合多步编码规划与复杂系统诊断。
    High,
    /// 超高强度：深度架构推演与疑难排障。
    #[serde(rename = "xhigh")]
    XHigh,
    /// 无上限全力推理（部分旗舰模型专属）。
    Max,
}

impl ReasoningEffort {
    /// 返回发送给各厂商线协议的标准小写字符串标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// 流式响应中推理摘要文本的展示策略（影响是否回吐思考过程给调用方展示）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    /// 服务端静默思考（仍保留签名/加密状态并计费），不回吐思考正文以降低首字延迟。
    Omitted,
    /// 返回人类可读或浓缩后的思考摘要，便于 CLI/UI 流式展示。
    #[default]
    Summarized,
}

impl ThinkingDisplay {
    /// 返回线协议使用的字符串值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Omitted => "omitted",
            Self::Summarized => "summarized",
        }
    }
}

/// Prompt Caching 缓存条目期望保留窗口（按厂商能力映射到对应档位）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTtl {
    /// 标准短窗口（Anthropic `5m` / OpenAI `30m`）。
    #[default]
    Standard,
    /// 扩展长窗口（Anthropic `1h` / OpenAI `12h`），适合长耗时构建、测试或人工审批等待。
    Extended,
}

/// 模型扩展思考的工作模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ThinkingMode {
    /// 关闭显式扩展思考（对思考常开的新旗舰如 Claude 5.6 将省略 `thinking` 字段而非发送 `disabled`）。
    #[default]
    Disabled,
    /// 自适应思考：由模型结合 `effort` 动态决定每步推理深度（Claude 5.6 / GPT-6.3 Astra 主推）。
    Adaptive {
        /// 思考过程展示模式。
        #[serde(default)]
        display: ThinkingDisplay,
    },
    /// 传统显式预算思考：为兼容旧版模型显式指定 `budget_tokens`。
    Budget {
        /// 思考阶段 Token 预算上限。
        budget_tokens: u32,
    },
}

/// 附着在推理请求与控制指令上的思考/推理模式配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingConfig {
    /// 思考模式（关闭 / 自适应 / 固定预算）。
    pub mode: ThinkingMode,
    /// 可选推理深度档位。
    pub effort: Option<ReasoningEffort>,
}

impl ThinkingConfig {
    /// 关闭扩展思考的默认配置。
    pub const fn disabled() -> Self {
        Self {
            mode: ThinkingMode::Disabled,
            effort: None,
        }
    }

    /// 构造默认带思考摘要展示的自适应推理配置。
    pub const fn adaptive(effort: ReasoningEffort) -> Self {
        Self::adaptive_with_display(effort, ThinkingDisplay::Summarized)
    }

    /// 构造指定展示模式与推理强度的自适应配置。
    pub const fn adaptive_with_display(effort: ReasoningEffort, display: ThinkingDisplay) -> Self {
        Self {
            mode: ThinkingMode::Adaptive { display },
            effort: Some(effort),
        }
    }

    /// 构造固定 Token 预算配置（适用于传统 Claude 4.x 等仅支持 `budget_tokens` 的模型）。
    pub const fn budget(budget_tokens: u32) -> Self {
        Self {
            mode: ThinkingMode::Budget { budget_tokens },
            effort: None,
        }
    }

    /// 判断当前配置是否实际启用了任何形式的推理思考。
    pub const fn is_enabled(&self) -> bool {
        !matches!(self.mode, ThinkingMode::Disabled) || self.effort.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_config_and_cache_ttl_round_trip() {
        for cfg in [
            ThinkingConfig::disabled(),
            ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            ThinkingConfig::adaptive_with_display(ReasoningEffort::Max, ThinkingDisplay::Omitted),
            ThinkingConfig::budget(4096),
        ] {
            let encoded = serde_json::to_string(&cfg).unwrap();
            let decoded: ThinkingConfig = serde_json::from_str(&encoded).unwrap();
            assert_eq!(cfg, decoded);
        }

        for ttl in [CacheTtl::Standard, CacheTtl::Extended] {
            let encoded = serde_json::to_string(&ttl).unwrap();
            let decoded: CacheTtl = serde_json::from_str(&encoded).unwrap();
            assert_eq!(ttl, decoded);
        }
    }
}
