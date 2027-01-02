//! 原生 OpenAI Responses API（`/v1/responses`）流式适配器，面向 GPT-6.3 Astra / GPT-6.2 等现代模型。
//!
//! # 协议设计亮点
//! - **强类型 Item 输入输出**：将标准 [`medal_protocol::Message`] 映射为平铺的 `instructions`、
//!   `developer`/`user`/`message`、`function_call` 与 `function_call_output` 项；
//! - **无状态加密推理无损往返**：默认配置 `store: false` 并携带
//!   `include: ["reasoning.encrypted_content"]`，从 `response.output_item.done` 提取
//!   `encrypted_content` 存入 [`medal_protocol::ContentBlock::Thinking::signature`]，并在下一轮作为
//!   `type: "reasoning"` 项原样回传，彻底兼容本地事件溯源 DAG、Fork 与 Compaction；
//! - **Prompt Cache 路由与保留控制**：映射 `prompt_cache_key` 与 `prompt_cache_retention`（`12h`）。

mod request;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};

#[cfg(test)]
pub(crate) use self::request::build_request_body;
pub(crate) use self::request::encode_request_body;
pub(crate) use self::stream::OpenAiResponsesSseParser;
use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    drive_sse_stream_with_options_into, map_reqwest_error, read_bounded_text_lossy,
    redact_headers_for_debug, redact_url_for_debug,
};

/// [`OpenAiResponsesProvider`] 连接与协议配置（自定义 `Debug` 自动脱敏密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct OpenAiResponsesConfig {
    /// 可选 Bearer Token。
    pub api_key: Option<String>,
    /// API 基础 URL（默认 `https://api.openai.com/v1`）。
    pub base_url: String,
    /// 可选组织 ID 请求头（`OpenAI-Organization`）。
    pub organization: Option<String>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保持确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 是否由服务端持久化响应状态（默认 `false` 无状态模式，保证本地 DAG/Fork/Compaction 一致性）。
    pub store: bool,
    /// 当 `store == false` 时是否请求服务端返回 `reasoning.encrypted_content` 以便下一轮无损回传。
    pub include_encrypted_reasoning: bool,
    /// 是否强制省略 `temperature`（推理模型在开启推理时传递采样温度会报错）。
    pub omit_temperature: bool,
    /// 可选基础设施服务档位（例如 `Some("fast".to_owned())`；注意 GPT-6.3 Astra 不再支持 `ultrafast`）。
    pub service_tier: Option<String>,
    /// 当请求开启 `CacheTtl::Extended` 时发送的 `prompt_cache_retention` 值（默认 `"24h"`，符合 OpenAI 官方规范）。
    pub extended_cache_retention: String,
    /// 是否发送 `prompt_cache_retention`：`None` 时仅在官方 `*.openai.com` 端点自动发送，避免第三方网关返回 400。
    pub send_extended_cache_retention: Option<bool>,
    /// HTTP 建立连接超时。
    pub connect_timeout: Duration,
    /// SSE 相邻实质数据帧之间的空闲超时（同时作为 HTTP 读超时）。
    pub idle_timeout: Duration,
    /// 可选单次请求总超时（默认 `None`）。
    pub request_timeout: Option<Duration>,
    /// 可选企业私有根 CA 证书 PEM 文件路径。
    pub ca_cert_path: Option<PathBuf>,
    /// 可选显式代理 URL（支持 `http://`/`https://`/`socks5h://`）。
    pub proxy_url: Option<String>,
    /// 声明给运行时的模型能力画像。
    pub capabilities: ProviderCapabilities,
}

impl OpenAiResponsesConfig {
    /// 使用 API Key 构造面向 `gpt-6.3-astra` 与 Responses API 的默认配置。
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: Some(api_key.into()),
            base_url: "https://api.openai.com/v1".to_owned(),
            organization: None,
            extra_headers: BTreeMap::new(),
            store: false,
            include_encrypted_reasoning: true,
            omit_temperature: true,
            service_tier: None,
            extended_cache_retention: "24h".to_owned(),
            send_extended_cache_retention: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::gpt_6_3_astra(),
        }
    }

    /// 链式覆盖端点 URL。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 链式设置 `service_tier`（如 `"fast"`）。
    #[must_use]
    pub fn with_service_tier(mut self, service_tier: impl Into<String>) -> Self {
        self.service_tier = Some(service_tier.into());
        self
    }

    /// 设置是否开启服务端状态托管。
    #[must_use]
    pub const fn with_store(mut self, store: bool) -> Self {
        self.store = store;
        self
    }

    /// 链式覆写 `CacheTtl::Extended` 对应的 `prompt_cache_retention` 值（如 `"24h"` 或 `"in_memory"`，传空串禁用）。
    #[must_use]
    pub fn with_extended_cache_retention(mut self, retention: impl Into<String>) -> Self {
        let value = retention.into();
        let enabled = !value.trim().is_empty();
        self.extended_cache_retention = value;
        self.send_extended_cache_retention = Some(enabled);
        self
    }

    /// 设置是否省略 `temperature`。
    #[must_use]
    pub const fn with_omit_temperature(mut self, omit: bool) -> Self {
        self.omit_temperature = omit;
        self
    }

    /// 链式设置建连超时。
    #[must_use]
    pub const fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// 链式设置 SSE 流式空闲超时。
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// 链式设置可选单次请求总超时。
    #[must_use]
    pub const fn with_request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 链式合并透传 HTTP 请求头。
    #[must_use]
    pub fn with_extra_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.extra_headers.extend(headers);
        self
    }

    /// 链式设置企业私有 CA 证书 PEM 路径。
    #[must_use]
    pub fn with_ca_cert_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_cert_path = Some(path.into());
        self
    }

    /// 链式设置显式代理地址。
    #[must_use]
    pub fn with_proxy_url(mut self, proxy_url: impl Into<String>) -> Self {
        let trimmed = proxy_url.into();
        if !trimmed.trim().is_empty() {
            self.proxy_url = Some(trimmed);
        }
        self
    }

    /// 批量应用共享 [`HttpClientConfig`] 中的超时、企业网络与透传头设置。
    #[must_use]
    pub fn with_http_config(mut self, http: &HttpClientConfig) -> Self {
        self.connect_timeout = http.connect_timeout;
        self.idle_timeout = http.idle_timeout;
        self.request_timeout = http.request_timeout;
        self.extra_headers.extend(http.extra_headers.clone());
        if let Some(ca) = &http.ca_cert_path {
            self.ca_cert_path = Some(ca.clone());
        }
        if let Some(proxy) = &http.proxy_url {
            self.proxy_url = Some(proxy.clone());
        }
        self
    }

    fn http_client_config(&self) -> HttpClientConfig {
        HttpClientConfig {
            connect_timeout: self.connect_timeout,
            idle_timeout: self.idle_timeout,
            request_timeout: self.request_timeout,
            extra_headers: self.extra_headers.clone(),
            api_version: None,
            ca_cert_path: self.ca_cert_path.clone(),
            proxy_url: self.proxy_url.clone(),
        }
    }
}

impl fmt::Debug for OpenAiResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("OpenAiResponsesConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("organization", &self.organization)
            .field("extra_headers", &redacted_headers)
            .field("store", &self.store)
            .field(
                "include_encrypted_reasoning",
                &self.include_encrypted_reasoning,
            )
            .field("omit_temperature", &self.omit_temperature)
            .field("service_tier", &self.service_tier)
            .field("extended_cache_retention", &self.extended_cache_retention)
            .field(
                "send_extended_cache_retention",
                &self.send_extended_cache_retention,
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// 原生对接 OpenAI Responses API（`/v1/responses`）的 [`ModelProvider`] 实现。
#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    config: OpenAiResponsesConfig,
    client: reqwest::Client,
}

impl fmt::Debug for OpenAiResponsesProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiResponsesProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OpenAiResponsesProvider {
    /// 创建 [`OpenAiResponsesProvider`] 实例并初始化复用 HTTP 连接池。
    pub fn new(config: OpenAiResponsesConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "openai responses base_url must not be empty".to_owned(),
            });
        }
        let client =
            build_http_client_for_url_with_config(&config.http_client_config(), &config.base_url)?;
        Self::with_client(config, client)
    }

    /// 使用调用方提供的共享 [`reqwest::Client`] 构造 [`OpenAiResponsesProvider`]，复用连接池。
    pub fn with_client(
        config: OpenAiResponsesConfig,
        client: reqwest::Client,
    ) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "openai responses base_url must not be empty".to_owned(),
            });
        }
        Ok(Self { config, client })
    }

    /// 返回底层共享 [`reqwest::Client`] 引用。
    pub const fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

#[async_trait]
impl ModelProvider for OpenAiResponsesProvider {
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
        let url = crate::gateway::endpoint(&self.config.base_url, "responses")?;
        let config = self.config.clone();
        let body =
            crate::http::encode_request_bytes(move || encode_request_body(&request, &config))
                .await?;

        let mut req_builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        if let Some(req_timeout) = self.config.request_timeout {
            req_builder = req_builder.timeout(req_timeout);
        }

        if let Some(key) = &self.config.api_key
            && !key.is_empty()
        {
            req_builder = req_builder.bearer_auth(key);
        }
        if let Some(org) = &self.config.organization {
            req_builder = req_builder.header("OpenAI-Organization", org);
        }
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

        Ok(drive_sse_stream_with_options_into(
            response,
            OpenAiResponsesSseParser::default(),
            self.config.idle_timeout,
            OpenAiResponsesSseParser::feed_into,
            OpenAiResponsesSseParser::finish_on_eof,
        ))
    }
}
