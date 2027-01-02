//! 原生 Anthropic Messages API（`/v1/messages`）流式适配器，完整对齐 2026-10-21 协议规范。
//!
//! # 协议细节与代际兼容处理
//! - **现代协议（默认 `2026-10-21` + Claude 5.6）**：使用 `Authorization: Bearer` 鉴权、
//!   `thinking: { "type": "adaptive", "display": ... }` 与顶层 `output_config.effort`
//!   控制五档推理深度，并严格省略已移除的 `temperature` 字段避免触发 HTTP 400；
//! - **经典兼容（`2023-06-01` 与 DeepSeek Anthropic 兼容端点）**：支持 `x-api-key`、
//!   `thinking: { "type": "enabled", "budget_tokens": ... }`，以及可选回传无签名 `thinking` 块；
//! - **Prompt Cache 断点与 TTL 优化**：支持 `Standard`（5m）与 `Extended`（`ttl: "1h"`）断点；
//! - **连续 `"user"` 消息自动合并**与 **完整 7 种 `stop_reason`**（含 `refusal`、`pause_turn`、
//!   以及将 `model_context_window_exceeded` 映射为 [`ProviderError::ContextOverflow`] 触发自动压缩重试）。

mod compat;
mod request;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};

use self::compat::should_attempt_legacy_2023_fallback;
pub(crate) use self::request::{build_request_body, encode_request_body};
pub(crate) use self::stream::AnthropicSseParser;
use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    drive_sse_stream_with_options_into, map_reqwest_error, read_bounded_text_lossy,
    redact_headers_for_debug, redact_url_for_debug,
};

/// Anthropic 请求鉴权头传输方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicAuth {
    /// 2026-10-21 新版默认鉴权方式：`Authorization: Bearer <token>`。
    #[default]
    Bearer,
    /// 传统鉴权方式：`x-api-key: <token>`（适用于 `2023-06-01` 或老旧网关）。
    ApiKeyHeader,
}

/// [`AnthropicProvider`] 连接配置与协议方言开关（自定义 `Debug` 自动脱敏密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct AnthropicConfig {
    /// API 密钥（`Bearer` 或 `x-api-key`）。
    pub api_key: String,
    /// API 基础 URL（默认 `https://api.anthropic.com`）。
    pub base_url: String,
    /// `anthropic-version` 请求头（默认 `2026-10-21`）。
    pub api_version: String,
    /// 鉴权请求头模式。
    pub auth: AnthropicAuth,
    /// 附加的 `anthropic-beta` 特性标识列表（发送时自动按 `,` 拼接）。
    pub beta_headers: Vec<String>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保持确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 是否强制省略 `temperature` 字段（`2026-10-21` 协议全局禁传采样参数，开启可防止 HTTP 400）。
    pub omit_temperature: bool,
    /// 是否允许回传不带加密 `signature` 的 `thinking` 块（适配 DeepSeek Anthropic 兼容端点）。
    pub allow_unsigned_thinking: bool,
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

impl AnthropicConfig {
    /// 使用指定 API Key 构造面向 Claude 5.6 与 `2026-10-21` 协议的现代配置。
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://api.anthropic.com".to_owned(),
            api_version: "2026-10-21".to_owned(),
            auth: AnthropicAuth::Bearer,
            beta_headers: Vec::new(),
            extra_headers: BTreeMap::new(),
            omit_temperature: true,
            allow_unsigned_thinking: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::claude_5_6(),
        }
    }

    /// 构造兼容传统 `2023-06-01` 版本（`x-api-key` + `budget_tokens` + 允许 `temperature`）的配置。
    pub fn legacy_2023(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://api.anthropic.com".to_owned(),
            api_version: "2023-06-01".to_owned(),
            auth: AnthropicAuth::ApiKeyHeader,
            beta_headers: Vec::new(),
            extra_headers: BTreeMap::new(),
            omit_temperature: false,
            allow_unsigned_thinking: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::default(),
        }
    }

    /// 构造面向 DeepSeek 官方 Anthropic 兼容端点（`https://api.deepseek.com/anthropic`）的预设。
    ///
    /// 设计意图：开启 `allow_unsigned_thinking`，避免工具循环第二轮因缺少 `thinking` 块被 DeepSeek 拒收。
    pub fn deepseek_anthropic(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://api.deepseek.com/anthropic".to_owned(),
            api_version: "2023-06-01".to_owned(),
            auth: AnthropicAuth::Bearer,
            beta_headers: Vec::new(),
            extra_headers: BTreeMap::new(),
            omit_temperature: false,
            allow_unsigned_thinking: true,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::deepseek_v4_1_flash(),
        }
    }

    /// 链式覆盖服务端点 URL（适用于代理网关或兼容端点）。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 链式覆盖 `anthropic-version` 头。
    #[must_use]
    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = api_version.into();
        self
    }

    /// 链式覆盖鉴权头模式。
    #[must_use]
    pub const fn with_auth(mut self, auth: AnthropicAuth) -> Self {
        self.auth = auth;
        self
    }

    /// 追加一个 `anthropic-beta` 特性标识（自动去重）。
    #[must_use]
    pub fn with_beta_header(mut self, beta: impl Into<String>) -> Self {
        let val = beta.into();
        if !val.trim().is_empty() && !self.beta_headers.contains(&val) {
            self.beta_headers.push(val);
        }
        self
    }

    /// 设置是否强制省略 `temperature` 字段。
    #[must_use]
    pub const fn with_omit_temperature(mut self, omit: bool) -> Self {
        self.omit_temperature = omit;
        self
    }

    /// 设置是否允许回传无签名的 `thinking` 块。
    #[must_use]
    pub const fn with_allow_unsigned_thinking(mut self, allow: bool) -> Self {
        self.allow_unsigned_thinking = allow;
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

    /// 链式设置自定义企业 CA 证书 PEM 路径。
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

    /// 批量应用共享 [`HttpClientConfig`] 中的企业网络、超时、透传头与可选 API 版本设置。
    #[must_use]
    pub fn with_http_config(mut self, http: &HttpClientConfig) -> Self {
        self.connect_timeout = http.connect_timeout;
        self.idle_timeout = http.idle_timeout;
        self.request_timeout = http.request_timeout;
        self.extra_headers.extend(http.extra_headers.clone());
        if let Some(version) = &http.api_version {
            self.api_version.clone_from(version);
        }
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
            api_version: Some(self.api_version.clone()),
            ca_cert_path: self.ca_cert_path.clone(),
            proxy_url: self.proxy_url.clone(),
        }
    }

    fn downgraded_to_legacy_2023(&self) -> Self {
        let mut legacy = self.clone();
        "2023-06-01".clone_into(&mut legacy.api_version);
        legacy.auth = AnthropicAuth::ApiKeyHeader;
        legacy
    }
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("AnthropicConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("auth", &self.auth)
            .field("beta_headers", &self.beta_headers)
            .field("extra_headers", &redacted_headers)
            .field("omit_temperature", &self.omit_temperature)
            .field("allow_unsigned_thinking", &self.allow_unsigned_thinking)
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// 原生对接 Anthropic Messages API 的 [`ModelProvider`] 实现。
#[derive(Clone)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    client: reqwest::Client,
    downgraded_legacy: Arc<AtomicBool>,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("config", &self.config)
            .field(
                "downgraded_legacy",
                &self.downgraded_legacy.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// 创建 [`AnthropicProvider`] 实例并初始化复用 HTTP 连接池。
    pub fn new(config: AnthropicConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "anthropic base_url must not be empty".to_owned(),
            });
        }
        let client =
            build_http_client_for_url_with_config(&config.http_client_config(), &config.base_url)?;
        Self::with_client(config, client)
    }

    /// 使用调用方提供的共享 [`reqwest::Client`] 构造 [`AnthropicProvider`]，实现跨模型/子代理连接池复用。
    pub fn with_client(
        config: AnthropicConfig,
        client: reqwest::Client,
    ) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "anthropic base_url must not be empty".to_owned(),
            });
        }
        Ok(Self {
            config,
            client,
            downgraded_legacy: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 返回底层共享 [`reqwest::Client`] 引用，供子代理等场景复用连接池。
    pub const fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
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
        let url = crate::gateway::anthropic_endpoint(&self.config.base_url, "messages")?;

        let prepare = |cfg: &AnthropicConfig| {
            let request = Arc::clone(&request);
            let config = cfg.clone();
            crate::http::encode_request_bytes(move || encode_request_body(&request, &config))
        };
        let send_with_config = |cfg: &AnthropicConfig, body: Vec<u8>| {
            let mut req_builder = self
                .client
                .post(url.clone())
                .header("anthropic-version", cfg.api_version.as_str())
                .header("content-type", "application/json");
            if let Some(req_timeout) = cfg.request_timeout {
                req_builder = req_builder.timeout(req_timeout);
            }
            req_builder = match cfg.auth {
                AnthropicAuth::Bearer => req_builder.bearer_auth(&cfg.api_key),
                AnthropicAuth::ApiKeyHeader => req_builder.header("x-api-key", &cfg.api_key),
            };
            if !cfg.beta_headers.is_empty() {
                req_builder = req_builder.header("anthropic-beta", cfg.beta_headers.join(","));
            }
            req_builder = apply_safe_extra_headers(req_builder, &cfg.extra_headers);
            req_builder.body(body).send()
        };

        let response = if self.downgraded_legacy.load(Ordering::Acquire) {
            let legacy_cfg = self.config.downgraded_to_legacy_2023();
            let legacy_body = prepare(&legacy_cfg).await?;
            let resp = send_with_config(&legacy_cfg, legacy_body)
                .await
                .map_err(map_reqwest_error)?;
            if !resp.status().is_success() {
                let status = resp.status();
                let headers = resp.headers().clone();
                let err_body = read_bounded_text_lossy(resp, MAX_ERROR_BODY_BYTES).await;
                return Err(classify_http_error(status, &headers, &err_body));
            }
            resp
        } else {
            let body = prepare(&self.config).await?;
            let resp = send_with_config(&self.config, body)
                .await
                .map_err(map_reqwest_error)?;

            if resp.status().is_success() {
                resp
            } else {
                let status = resp.status();
                let headers = resp.headers().clone();
                let err_body = read_bounded_text_lossy(resp, MAX_ERROR_BODY_BYTES).await;

                // 先读取有界错误体再决定是否降级：仅在鉴权/版本/现代专有字段不兼容时尝试
                // 2023-06-01 + x-api-key 回退，绝不对 context overflow 或工具 Schema 错误盲目重试。
                if self.config.api_version == "2026-10-21"
                    && self.config.auth == AnthropicAuth::Bearer
                    && !self.config.api_key.trim().is_empty()
                    && should_attempt_legacy_2023_fallback(status, &err_body)
                {
                    let legacy_cfg = self.config.downgraded_to_legacy_2023();
                    let legacy_body = prepare(&legacy_cfg).await?;
                    if let Ok(fallback) = send_with_config(&legacy_cfg, legacy_body).await
                        && fallback.status().is_success()
                    {
                        self.downgraded_legacy.store(true, Ordering::Release);
                        fallback
                    } else {
                        return Err(classify_http_error(status, &headers, &err_body));
                    }
                } else {
                    return Err(classify_http_error(status, &headers, &err_body));
                }
            }
        };

        Ok(drive_sse_stream_with_options_into(
            response,
            AnthropicSseParser::default(),
            self.config.idle_timeout,
            AnthropicSseParser::feed_into,
            AnthropicSseParser::finish_on_eof,
        ))
    }
}
