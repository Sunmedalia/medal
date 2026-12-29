//! 未配置凭据或网关时的交互占位 [`ModelProvider`] 实现。
//!
//! # 设计定位
//! 允许交互式 TUI 在尚未配置 API Key 或端点损坏时先行启动，保留完整的模型能力画像
//! 供上下文预算展示，同时在任何意外推理调用处返回确定性 [`ProviderError::Authentication`]。

use async_trait::async_trait;
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
};

/// 当目标模型尚缺有效凭据或自定义网关 URL 时使用的安全占位适配器。
#[derive(Debug, Clone)]
pub struct UnconfiguredProvider {
    provider_id: String,
    model_id: String,
    capabilities: ProviderCapabilities,
    reason: String,
}

impl UnconfiguredProvider {
    /// 构造未配置占位 [`ModelProvider`]，保留模型静态能力画像并携带诊断原因。
    pub fn new(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        capabilities: ProviderCapabilities,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            capabilities,
            reason: reason.into(),
        }
    }

    /// 返回关联的提供商标识。
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// 返回关联的模型标识。
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// 返回触发占位降级的原因描述。
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

#[async_trait]
impl ModelProvider for UnconfiguredProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        Err(ProviderError::Authentication {
            message: format!(
                "{} (run /login to configure credentials for '{}')",
                self.reason, self.provider_id
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use medal_core::{ReasoningEffort, ThinkingConfig};

    use super::*;

    #[tokio::test]
    async fn unconfigured_provider_preserves_capabilities_and_fails_with_auth_error() {
        let caps = ProviderCapabilities::claude_5_6();
        let provider = UnconfiguredProvider::new(
            "anthropic",
            "claude-sonnet-5-6",
            caps.clone(),
            "missing API key",
        );
        assert_eq!(provider.capabilities(), caps);
        assert_eq!(provider.provider_id(), "anthropic");
        assert_eq!(provider.model_id(), "claude-sonnet-5-6");

        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: "sys".to_owned(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
            enable_prompt_cache: true,
            cache_ttl: medal_core::CacheTtl::Standard,
            cache_key: None,
        };
        let Err(err) = provider.stream(req).await else {
            panic!("expected authentication error");
        };
        assert!(matches!(
            err,
            ProviderError::Authentication { ref message }
                if message.contains("/login") && message.contains("anthropic")
        ));
    }
}
