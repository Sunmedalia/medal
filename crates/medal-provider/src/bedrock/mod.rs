//! 原生 AWS Bedrock Converse Stream 适配器（纯安全 Rust AWS SigV4 签名 + 二进制 EventStream 解码）。

mod request;
mod sigv4;
mod stream;
#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};
use percent_encoding::utf8_percent_encode;
use time::OffsetDateTime;

pub(crate) use self::request::build_converse_request_body;
use self::sigv4::AWS_URI_ENCODE_SET;
pub use self::sigv4::{SigV4Params, sign_sigv4_headers};
use self::stream::drive_bedrock_eventstream;
use crate::credentials::{AwsEnvCredential, CredentialProvider, ResolvedCredential};
use crate::http::{
    DEFAULT_SSE_IDLE_TIMEOUT, MAX_ERROR_BODY_BYTES, build_http_client_for_url, classify_http_error,
    map_reqwest_error, read_bounded_text_lossy,
};

/// [`BedrockProvider`] 连接配置。
#[derive(Clone)]
pub struct BedrockConfig {
    /// 目标 AWS 区域（例如 `us-east-1`）。
    pub region: String,
    /// 可选自定义 Bedrock Runtime 端点（为空时使用 `https://bedrock-runtime.<region>.amazonaws.com`）。
    pub endpoint_override: Option<String>,
    /// 异步 AWS SigV4 凭据提供者（默认读取标准 `AWS_*` 环境变量）。
    pub credential: Arc<dyn CredentialProvider>,
    /// 模型能力声明。
    pub capabilities: ProviderCapabilities,
    /// HTTP 连接超时。
    pub connect_timeout: Duration,
}

impl fmt::Debug for BedrockConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BedrockConfig")
            .field("region", &self.region)
            .field("endpoint_override", &self.endpoint_override)
            .field("credential", &self.credential.name())
            .field("capabilities", &self.capabilities)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl BedrockConfig {
    /// 基于标准 AWS 环境变量凭据构造 Bedrock 配置。
    pub fn from_env(region: impl Into<String>) -> Self {
        let region_str = region.into();
        Self {
            credential: Arc::new(AwsEnvCredential::new(region_str.clone())),
            region: region_str,
            endpoint_override: None,
            capabilities: ProviderCapabilities::default(),
            connect_timeout: Duration::from_secs(30),
        }
    }

    /// 覆盖 Bedrock Runtime 基础地址。
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_override = Some(endpoint.into());
        self
    }

    /// 构造 Bedrock Converse Stream 端点 URL 与路径。
    pub fn converse_stream_url(&self, model_id: &str, active_region: &str) -> (String, String) {
        let base = self.endpoint_override.as_deref().map_or_else(
            || format!("https://bedrock-runtime.{active_region}.amazonaws.com"),
            |s| s.trim_end_matches('/').to_owned(),
        );
        let encoded_model = utf8_percent_encode(model_id, AWS_URI_ENCODE_SET).to_string();
        let path = format!("/model/{encoded_model}/converse-stream");
        (format!("{base}{path}"), path)
    }
}

/// 原生 AWS Bedrock Converse Stream 模型适配器。
pub struct BedrockProvider {
    config: BedrockConfig,
    client: reqwest::Client,
}

impl fmt::Debug for BedrockProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BedrockProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl BedrockProvider {
    /// 创建 [`BedrockProvider`] 实例。
    pub fn new(config: BedrockConfig) -> Result<Self, CoreError> {
        let base = config
            .endpoint_override
            .as_deref()
            .unwrap_or("https://bedrock-runtime.us-east-1.amazonaws.com");
        let client = build_http_client_for_url(config.connect_timeout, base)?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl ModelProvider for BedrockProvider {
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
        let cred = self.config.credential.resolve().await?;
        let ResolvedCredential::AwsSigV4 {
            access_key_id,
            secret_access_key,
            session_token,
            region,
        } = cred
        else {
            return Err(ProviderError::Authentication {
                message: "BedrockProvider requires AWS SigV4 credentials".to_owned(),
            });
        };

        let active_region = if region.is_empty() {
            self.config.region.clone()
        } else {
            region
        };
        let (url_str, raw_path) = self
            .config
            .converse_stream_url(&request.model, &active_region);
        let parsed_url =
            url::Url::parse(&url_str).map_err(|err| ProviderError::InvalidRequest {
                message: format!("invalid Bedrock URL: {err}"),
            })?;
        let host = parsed_url
            .host_str()
            .map(|h| match parsed_url.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_owned(),
            })
            .ok_or_else(|| ProviderError::InvalidRequest {
                message: "Bedrock URL missing host".to_owned(),
            })?;

        let (body_bytes, signed) =
            tokio::task::spawn_blocking(move || {
                let body_bytes = serde_json::to_vec(&build_converse_request_body(&request))
                    .map_err(|err| ProviderError::InvalidRequest {
                        message: format!("failed to encode provider request: {err}"),
                    })?;
                let signed = sign_sigv4_headers(
                    &SigV4Params {
                        method: "POST",
                        host: &host,
                        canonical_uri: &raw_path,
                        canonical_query: "",
                        service: "bedrock",
                        region: &active_region,
                        access_key_id: &access_key_id,
                        secret_access_key: &secret_access_key,
                        session_token: session_token.as_deref(),
                        payload: &body_bytes,
                    },
                    OffsetDateTime::now_utc(),
                );
                Ok::<_, ProviderError>((body_bytes, signed))
            })
            .await
            .map_err(|err| ProviderError::InvalidRequest {
                message: format!("request preparation task failed: {err}"),
            })??;

        let mut req_builder = self
            .client
            .post(url_str)
            .header("content-type", "application/json")
            .header("accept", "application/vnd.amazon.eventstream");
        for (k, v) in signed {
            req_builder = req_builder.header(k, v);
        }

        let response = req_builder
            .body(body_bytes)
            .send()
            .await
            .map_err(map_reqwest_error)?;

        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let err_body = read_bounded_text_lossy(response, MAX_ERROR_BODY_BYTES).await;
            return Err(classify_http_error(status, &headers, &err_body));
        }

        let raw_bytes = response
            .bytes_stream()
            .map(|res| res.map_err(map_reqwest_error));
        Ok(drive_bedrock_eventstream(
            raw_bytes,
            DEFAULT_SSE_IDLE_TIMEOUT,
        ))
    }
}
