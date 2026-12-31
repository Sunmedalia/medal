//! 原生 Azure OpenAI Service 适配器（支持 Deployment 路由、`api-version`、`api-key` 与 Entra ID Bearer 令牌）。

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

/// RFC 3986 非保留字符集之外的全部字符做百分号编码（保留 `A-Z a-z 0-9 - . _ ~` 原样透传给 Azure）。
const AZURE_PATH_QUERY_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

use crate::credentials::{CredentialProvider, ResolvedCredential, StaticCredential};
use crate::http::{
    DEFAULT_SSE_IDLE_TIMEOUT, MAX_ERROR_BODY_BYTES, apply_safe_extra_headers,
    build_http_client_for_url, classify_http_error, drive_sse_stream_with_options,
    map_reqwest_error, read_bounded_text_lossy,
};
use crate::openai::{
    ChatReasoningStyle, MaxTokensField, OpenAiConfig, OpenAiSseParser, ReasoningHistoryPolicy,
    SystemRole, TemperaturePolicy, build_request_body,
};

/// Azure OpenAI 默认 API 版本。
pub const DEFAULT_AZURE_API_VERSION: &str = "2025-04-01-preview";

/// [`AzureOpenAiProvider`] 连接配置。
#[derive(Clone)]
pub struct AzureOpenAiConfig {
    /// Azure 资源根地址（例如 `https://my-resource.openai.azure.com`）。
    pub endpoint: String,
    /// 可选显式 Deployment 名称；为 `None` 时回退到 `request.model`。
    pub deployment: Option<String>,
    /// Azure API 版本号（默认 `2025-04-01-preview`）。
    pub api_version: String,
    /// 异步凭据提供者（默认使用 `api-key` 头，也支持 Entra ID Bearer Token）。
    pub credential: Arc<dyn CredentialProvider>,
    /// 底层 OpenAI 方言参数与能力画像。
    pub capabilities: ProviderCapabilities,
    /// 额外自定义 HTTP 请求头。
    pub extra_headers: BTreeMap<String, String>,
    /// 连接超时。
    pub connect_timeout: Duration,
}

impl fmt::Debug for AzureOpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureOpenAiConfig")
            .field("endpoint", &self.endpoint)
            .field("deployment", &self.deployment)
            .field("api_version", &self.api_version)
            .field("credential", &self.credential.name())
            .field("capabilities", &self.capabilities)
            .field("extra_headers_count", &self.extra_headers.len())
            .field("connect_timeout", &self.connect_timeout)
            .finish_non_exhaustive()
    }
}

impl AzureOpenAiConfig {
    /// 使用 Azure OpenAI `api-key` 构造配置。
    pub fn with_api_key(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            deployment: None,
            api_version: DEFAULT_AZURE_API_VERSION.to_owned(),
            credential: Arc::new(StaticCredential::header("api-key", api_key)),
            capabilities: ProviderCapabilities::default(),
            extra_headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(30),
        }
    }

    /// 绑定显式 Deployment 名称。
    #[must_use]
    pub fn with_deployment(mut self, deployment: impl Into<String>) -> Self {
        self.deployment = Some(deployment.into());
        self
    }

    /// 覆盖 `api-version` 查询参数。
    #[must_use]
    pub fn with_api_version(mut self, version: impl Into<String>) -> Self {
        self.api_version = version.into();
        self
    }

    /// 构造目标部署的完整 Chat Completions 请求 URL。
    pub fn chat_completions_url(&self, model: &str) -> String {
        let base = self.endpoint.trim_end_matches('/');
        let dep = self.deployment.as_deref().unwrap_or(model);
        let encoded_dep = utf8_percent_encode(dep, AZURE_PATH_QUERY_ENCODE_SET);
        let encoded_ver = utf8_percent_encode(&self.api_version, AZURE_PATH_QUERY_ENCODE_SET);
        format!(
            "{base}/openai/deployments/{encoded_dep}/chat/completions?api-version={encoded_ver}"
        )
    }
}

/// 原生 Azure OpenAI 流式模型适配器。
pub struct AzureOpenAiProvider {
    config: AzureOpenAiConfig,
    client: reqwest::Client,
}

impl fmt::Debug for AzureOpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureOpenAiProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AzureOpenAiProvider {
    /// 创建 [`AzureOpenAiProvider`] 实例。
    pub fn new(config: AzureOpenAiConfig) -> Result<Self, CoreError> {
        if config.endpoint.trim().is_empty() {
            return Err(CoreError::Config {
                message: "azure openai endpoint must not be empty".to_owned(),
            });
        }
        let client = build_http_client_for_url(config.connect_timeout, &config.endpoint)?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl ModelProvider for AzureOpenAiProvider {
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
        let url = self.config.chat_completions_url(&request.model);
        let mut dialect = OpenAiConfig::new("");
        dialect.capabilities = self.config.capabilities.clone();
        dialect.max_tokens_field = MaxTokensField::MaxCompletionTokens;
        dialect.system_role = SystemRole::Developer;
        dialect.reasoning_style = ChatReasoningStyle::ReasoningEffort;
        dialect.reasoning_history = ReasoningHistoryPolicy::Drop;
        dialect.temperature_policy = TemperaturePolicy::OmitWhenReasoning;
        let body =
            crate::http::encode_request(move || build_request_body(&request, &dialect)).await?;

        let cred = self.config.credential.resolve().await?;
        let mut req_builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        req_builder = match cred {
            ResolvedCredential::Bearer(tok) => req_builder.bearer_auth(tok),
            ResolvedCredential::Header { name, value } => req_builder.header(name, value),
            _ => req_builder,
        };
        req_builder = apply_safe_extra_headers(req_builder, &self.config.extra_headers);

        let response = req_builder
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

        Ok(drive_sse_stream_with_options(
            response,
            OpenAiSseParser::default(),
            DEFAULT_SSE_IDLE_TIMEOUT,
            |parser, _evt, data| parser.feed(data),
            OpenAiSseParser::finish_on_eof,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_azure_deployment_url_and_redacts_debug() {
        let cfg =
            AzureOpenAiConfig::with_api_key("https://demo.openai.azure.com/", "azure-secret-key")
                .with_deployment("gpt-4o-prod")
                .with_api_version("2025-04-01-preview");
        assert_eq!(
            cfg.chat_completions_url("ignored-model"),
            "https://demo.openai.azure.com/openai/deployments/gpt-4o-prod/chat/completions?api-version=2025-04-01-preview"
        );
        let escaped = AzureOpenAiConfig::with_api_key("https://demo.openai.azure.com", "k")
            .with_deployment("team/gpt 4o")
            .with_api_version("2025-04-01&evil=1");
        assert_eq!(
            escaped.chat_completions_url("ignored"),
            "https://demo.openai.azure.com/openai/deployments/team%2Fgpt%204o/chat/completions?api-version=2025-04-01%26evil%3D1"
        );
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("azure-secret-key"));
    }
}
