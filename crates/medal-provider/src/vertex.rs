//! 原生 Google Cloud Vertex AI 适配器（支持 Google ADC 异步令牌刷新与 Gemini / Claude on Vertex 路由）。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};
use serde_json::{Value, json};

use crate::anthropic::{
    AnthropicConfig, AnthropicSseParser, build_request_body as build_anthropic_body,
};
use crate::credentials::{CredentialProvider, GoogleAdcCredential, ResolvedCredential};
use crate::gemini::{GeminiSseParser, build_request_body as build_gemini_body};
use crate::http::{
    DEFAULT_SSE_IDLE_TIMEOUT, MAX_ERROR_BODY_BYTES, build_http_client_for_url, classify_http_error,
    drive_sse_stream_with_options, map_reqwest_error, read_bounded_text_lossy,
};

/// Vertex AI 模型发布商协议族。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VertexPublisher {
    /// Google Gemini 系列模型（`publishers/google/models/{model}:streamGenerateContent?alt=sse`）。
    Google,
    /// Anthropic Claude on Vertex（`publishers/anthropic/models/{model}:streamRawPredict`）。
    Anthropic,
}

impl VertexPublisher {
    /// 根据模型 ID 自动推断 Vertex 发布商协议。
    pub fn infer_from_model(model: &str) -> Self {
        if model.to_ascii_lowercase().contains("claude") {
            Self::Anthropic
        } else {
            Self::Google
        }
    }
}

/// [`VertexProvider`] 连接配置。
#[derive(Clone)]
pub struct VertexConfig {
    /// GCP Project ID（例如 `"my-gcp-project"`）。
    pub project_id: String,
    /// Vertex AI 区域（例如 `"us-central1"`、`"europe-west4"` 或 `"global"`）。
    pub location: String,
    /// 异步 ADC 凭据提供者（默认 [`GoogleAdcCredential`]）。
    pub credential: Arc<dyn CredentialProvider>,
    /// 可选覆盖发布商（默认按模型 ID 自动识别 Gemini / Claude）。
    pub publisher_override: Option<VertexPublisher>,
    /// 可选显式 Gemini Context Caching 资源名称。
    pub cached_content: Option<String>,
    /// 模型能力声明。
    pub capabilities: ProviderCapabilities,
    /// 连接超时。
    pub connect_timeout: Duration,
}

impl fmt::Debug for VertexConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VertexConfig")
            .field("project_id", &self.project_id)
            .field("location", &self.location)
            .field("credential", &self.credential.name())
            .field("publisher_override", &self.publisher_override)
            .field("cached_content", &self.cached_content)
            .field("capabilities", &self.capabilities)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl VertexConfig {
    /// 基于 Google ADC 构造 Vertex AI 配置。
    pub fn new(project_id: impl Into<String>, location: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            location: location.into(),
            credential: Arc::new(GoogleAdcCredential::new()),
            publisher_override: None,
            cached_content: None,
            capabilities: ProviderCapabilities {
                context_window: 1_048_576,
                max_output_tokens: 65_536,
                supports_thinking: true,
                supports_prompt_cache: true,
                supports_tool_use: true,
            },
            connect_timeout: Duration::from_secs(30),
        }
    }

    /// 构造 Vertex AI 端点 URL。
    pub fn endpoint_url(&self, model: &str, publisher: VertexPublisher) -> String {
        let host = if self.location.eq_ignore_ascii_case("global") {
            "aiplatform.googleapis.com".to_owned()
        } else {
            format!("{}-aiplatform.googleapis.com", self.location)
        };
        let project = self.project_id.trim();
        let location = self.location.trim();
        match publisher {
            VertexPublisher::Google => format!(
                "https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse"
            ),
            VertexPublisher::Anthropic => format!(
                "https://{host}/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:streamRawPredict"
            ),
        }
    }
}

/// 原生 Google Cloud Vertex AI 流式模型适配器。
pub struct VertexProvider {
    config: VertexConfig,
    client: reqwest::Client,
}

impl fmt::Debug for VertexProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VertexProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl VertexProvider {
    /// 创建 [`VertexProvider`] 实例。
    pub fn new(config: VertexConfig) -> Result<Self, CoreError> {
        if config.project_id.trim().is_empty() {
            return Err(CoreError::Config {
                message: "vertex project_id must not be empty (set GOOGLE_CLOUD_PROJECT)"
                    .to_owned(),
            });
        }
        let client =
            build_http_client_for_url(config.connect_timeout, "https://aiplatform.googleapis.com")?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl ModelProvider for VertexProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.config.capabilities.clone()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.stream_shared(Arc::new(request)).await
    }

    async fn stream_shared(
        &self,
        request: Arc<ModelRequest>,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let publisher = self
            .config
            .publisher_override
            .unwrap_or_else(|| VertexPublisher::infer_from_model(&request.model));
        let url = self.config.endpoint_url(&request.model, publisher);

        let cred = self.config.credential.resolve().await?;
        let token = match cred {
            ResolvedCredential::Bearer(t) => t,
            ResolvedCredential::Header { value, .. } => value,
            _ => {
                return Err(ProviderError::Authentication {
                    message: "Vertex AI requires an OAuth Bearer token via Google ADC".to_owned(),
                });
            }
        };

        let capabilities = self.config.capabilities.clone();
        let cached_content = self.config.cached_content.clone();
        let body = crate::http::encode_request(move || match publisher {
            VertexPublisher::Google => build_gemini_body(&request, cached_content.as_deref()),
            VertexPublisher::Anthropic => {
                let mut ant_cfg = AnthropicConfig::new("");
                "vertex-2023-10-16".clone_into(&mut ant_cfg.api_version);
                ant_cfg.capabilities = capabilities;
                let mut val = build_anthropic_body(&request, &ant_cfg);
                if let Value::Object(map) = &mut val {
                    map.remove("model");
                    map.insert("anthropic_version".to_owned(), json!("vertex-2023-10-16"));
                }
                val
            }
        })
        .await?;

        let response = self
            .client
            .post(url)
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(map_reqwest_error)?;

        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let err_body = read_bounded_text_lossy(response, MAX_ERROR_BODY_BYTES).await;
            return Err(classify_http_error(status, &headers, &err_body));
        }

        match publisher {
            VertexPublisher::Google => Ok(drive_sse_stream_with_options(
                response,
                GeminiSseParser::default(),
                DEFAULT_SSE_IDLE_TIMEOUT,
                |parser, _evt, data| parser.feed(data),
                GeminiSseParser::finish_on_eof,
            )),
            VertexPublisher::Anthropic => Ok(drive_sse_stream_with_options(
                response,
                AnthropicSseParser::default(),
                DEFAULT_SSE_IDLE_TIMEOUT,
                AnthropicSseParser::feed,
                AnthropicSseParser::finish_on_eof,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_vertex_regional_and_global_urls_for_google_and_anthropic() {
        let regional = VertexConfig::new("my-proj", "us-central1");
        assert_eq!(
            regional.endpoint_url("gemini-2.5-pro", VertexPublisher::Google),
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            regional.endpoint_url("claude-sonnet-4@20250514", VertexPublisher::Anthropic),
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-proj/locations/us-central1/publishers/anthropic/models/claude-sonnet-4@20250514:streamRawPredict"
        );

        let global = VertexConfig::new("my-proj", "global");
        assert!(
            global
                .endpoint_url("gemini-2.5-pro", VertexPublisher::Google)
                .starts_with("https://aiplatform.googleapis.com/v1/")
        );
        assert_eq!(
            VertexPublisher::infer_from_model("claude-sonnet-4"),
            VertexPublisher::Anthropic
        );
        assert_eq!(
            VertexPublisher::infer_from_model("gemini-2.5-pro"),
            VertexPublisher::Google
        );
    }
}
