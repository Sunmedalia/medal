//! 跨厂商共享的 HTTP 客户端构造、重定向安全策略、SSE 驱动与状态码/退避解析辅助模块。

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{self, Write as _};
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use medal_core::{BoxStream, CoreError, ModelStreamEvent, ProviderError};
use medal_protocol::{ContentBlock, MediaSource, ToolOutputBlock};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};

use crate::sse::{DEFAULT_MAX_SSE_BUFFER_BYTES, SseDecoder, SseFrame};

/// 请求构造会读取并校验本地 Blob、编码媒体、序列化大段历史，统一交给阻塞线程池。
pub(crate) async fn encode_request(
    build: impl FnOnce() -> Value + Send + 'static,
) -> Result<Vec<u8>, ProviderError> {
    tokio::task::spawn_blocking(move || serde_json::to_vec(&build()))
        .await
        .map_err(|err| ProviderError::InvalidRequest {
            message: format!("request preparation task failed: {err}"),
        })?
        .map_err(|err| ProviderError::InvalidRequest {
            message: format!("failed to encode provider request: {err}"),
        })
}

/// 允许从本地外置 `BlobRef` 加载的最大媒体字节数（20 MiB）。
const MAX_MEDIA_BLOB_BYTES: u64 = 20 * 1024 * 1024;

/// 默认 HTTP 建立连接超时。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// SSE 流式接收相邻实质数据帧之间的默认空闲超时（同时作为默认 HTTP 读超时）。
pub const DEFAULT_SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// 服务端显式 `Retry-After` / 速率限制重置头允许的最大等待上限（120 秒）。
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// 读取上游错误响应正文时的最大字节数（64 KiB），防止异常响应体导致内存膨胀。
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// 拉取 `models.dev` 目录 JSON 时的最大字节数（16 MiB）。
pub(crate) const MAX_MODELS_DEV_BODY_BYTES: usize = 16 * 1024 * 1024;

const MAX_REDIRECT_HOPS: usize = 5;

/// 面向企业网络与慢速本地模型的共享 HTTP 客户端配置（自定义 `Debug` 自动脱敏敏感头与代理凭据）。
#[derive(Clone, PartialEq, Eq)]
pub struct HttpClientConfig {
    /// TCP/TLS 建连超时（默认 15s）。
    pub connect_timeout: Duration,
    /// SSE 相邻实质数据帧之间的空闲超时（同时作为 HTTP 读超时，默认 180s）。
    pub idle_timeout: Duration,
    /// 可选单次请求总超时（默认 `None`，避免误杀长时间推理流）。
    pub request_timeout: Option<Duration>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保证确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 可选 API 版本覆盖（如 Anthropic `anthropic-version`）。
    pub api_version: Option<String>,
    /// 可选企业私有根 CA 证书 PEM 文件路径。
    pub ca_cert_path: Option<PathBuf>,
    /// 可选显式代理 URL（支持 `http://`、`https://`、`socks5://`、`socks5h://`）。
    pub proxy_url: Option<String>,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            extra_headers: BTreeMap::new(),
            api_version: None,
            ca_cert_path: None,
            proxy_url: None,
        }
    }
}

impl HttpClientConfig {
    /// 创建默认 [`HttpClientConfig`]。
    pub fn new() -> Self {
        Self::default()
    }

    /// 链式设置建连超时。
    #[must_use]
    pub const fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// 链式设置流式空闲超时（同时作用于 HTTP 读超时）。
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// 链式设置可选整体请求超时。
    #[must_use]
    pub const fn with_request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 追加单个透传 HTTP 请求头。
    #[must_use]
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.insert(name.into(), value.into());
        self
    }

    /// 合并一组透传 HTTP 请求头。
    #[must_use]
    pub fn with_extra_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.extra_headers.extend(headers);
        self
    }

    /// 链式设置可选 API 版本覆写。
    #[must_use]
    pub fn with_api_version(mut self, version: impl Into<String>) -> Self {
        let v = version.into();
        if !v.trim().is_empty() {
            self.api_version = Some(v);
        }
        self
    }

    /// 链式设置企业私有 CA 证书 PEM 文件路径。
    #[must_use]
    pub fn with_ca_cert_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_cert_path = Some(path.into());
        self
    }

    /// 链式设置显式 HTTP/SOCKS 代理地址。
    #[must_use]
    pub fn with_proxy_url(mut self, proxy_url: impl Into<String>) -> Self {
        let trimmed = proxy_url.into();
        if !trimmed.trim().is_empty() {
            self.proxy_url = Some(trimmed);
        }
        self
    }
}

impl fmt::Debug for HttpClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("HttpClientConfig")
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("extra_headers", &redacted_headers)
            .field("api_version", &self.api_version)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .finish()
    }
}

pub(crate) fn redact_headers_for_debug(headers: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    headers
        .iter()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let sensitive = lower.contains("auth")
                || lower.contains("key")
                || lower.contains("token")
                || lower.contains("secret")
                || lower.contains("cookie")
                || lower.contains("credential")
                || lower.contains("password");
            (
                k.as_str(),
                if sensitive { "<redacted>" } else { v.as_str() },
            )
        })
        .collect()
}

const RESERVED_EXTRA_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "content-type",
    "content-length",
    "host",
    "transfer-encoding",
    "connection",
];

fn is_reserved_extra_header(name: &str) -> bool {
    let trimmed = name.trim();
    RESERVED_EXTRA_HEADERS
        .iter()
        .any(|reserved| trimmed.eq_ignore_ascii_case(reserved))
}

/// 将用户配置的 `extra_headers` 安全地附加到请求构造器中，
/// 自动跳过认证与 HTTP 帧传输保留头（忽略大小写）并记录告警日志。
pub(crate) fn apply_safe_extra_headers(
    mut req: reqwest::RequestBuilder,
    extra_headers: &BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (k, v) in extra_headers {
        if is_reserved_extra_header(k) {
            tracing::warn!(
                header = %k,
                "skipping reserved header configured in extra_headers"
            );
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

pub(crate) fn redact_url_for_debug(raw: &str) -> String {
    match reqwest::Url::parse(raw.trim()) {
        Ok(mut parsed) => {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                let _ = parsed.set_username("<redacted>");
                let _ = parsed.set_password(None);
            }
            let had_query = parsed.query().is_some();
            if had_query {
                parsed.set_query(None);
                format!("{parsed}?<redacted>")
            } else {
                parsed.to_string()
            }
        }
        Err(_) => "<invalid-url>".to_owned(),
    }
}

/// 判断已解析 URL 是否指向本机回环地址（`localhost`、`*.localhost`、`127.0.0.0/8`、`::1`）。
pub(crate) fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    let stripped = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(lower.as_str());
    stripped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// 判断基础 URL 主机是否为本机回环地址（防 `https://localhost.attacker.com` 等子串欺骗）。
pub fn is_loopback_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    is_loopback_url(&url)
}

/// 判断基础 URL 主机是否指向本机回环、`.local` 域名或私有/链路本地局域网 IP。
pub fn is_local_or_lan_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    if is_loopback_url(&url) {
        return true;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if host
        .rsplit_once('.')
        .is_some_and(|(label, tld)| !label.is_empty() && tld.eq_ignore_ascii_case("local"))
    {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    let stripped = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(lower.as_str());
    match stripped.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local(),
        Ok(IpAddr::V6(v6)) => {
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

/// 判断基础 URL 主机是否属于 DeepSeek 官方域名（防 `evil-deepseek.com.attacker.test` 子串欺骗）。
pub(crate) fn is_deepseek_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    url.host_str().is_some_and(|host| {
        let lower = host.to_ascii_lowercase();
        lower == "deepseek.com" || lower.ends_with(".deepseek.com")
    })
}

/// 判断基础 URL 主机是否属于 OpenAI 官方域名（`api.openai.com` 或 `*.openai.com`）。
pub(crate) fn is_openai_official_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    url.host_str().is_some_and(|host| {
        let lower = host.to_ascii_lowercase();
        lower == "openai.com" || lower.ends_with(".openai.com")
    })
}

/// 规范化历史回放中的 `ToolUse::input`：对非 JSON Object 值统一包装为
/// `{ "_invalid_input": ... }`，防止三大线协议因历史坏 JSON 永久返回 HTTP 400。
pub(crate) fn normalize_tool_use_input(input: &Value) -> Cow<'_, Value> {
    if input.is_object() {
        Cow::Borrowed(input)
    } else {
        Cow::Owned(json!({ "_invalid_input": input }))
    }
}

/// 安装禁止跨主机、跨端口或 HTTPS 降级跳转的重定向策略，防止 `Authorization`、`x-api-key`
/// 与 `extra_headers` 随 3xx 重定向泄露到第三方主机。
pub(crate) fn same_host_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECT_HOPS {
            return attempt.error("too many redirects");
        }
        let Some(origin) = attempt.previous().first() else {
            return attempt.follow();
        };
        let next = attempt.url();
        let same_host = origin
            .host_str()
            .zip(next.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
        let same_port = origin.port_or_known_default() == next.port_or_known_default();
        let scheme_downgrade = origin.scheme() == "https" && next.scheme() != "https";

        if !same_host || !same_port || scheme_downgrade {
            return attempt.error(
                "refused cross-host or scheme-downgrade redirect to protect API credentials",
            );
        }
        attempt.follow()
    })
}

/// 构造可跨多个 Provider / 子代理模型解析器复用的共享 [`reqwest::Client`] 连接池。
pub fn build_shared_http_client(
    config: &HttpClientConfig,
    base_url: Option<&str>,
) -> Result<reqwest::Client, CoreError> {
    build_http_client_for_url_with_config(config, base_url.unwrap_or(""))
}

/// 构造带连接超时与安全重定向策略的 [`reqwest::Client`]。
#[allow(dead_code)]
pub(crate) fn build_http_client(connect_timeout: Duration) -> Result<reqwest::Client, CoreError> {
    build_http_client_for_url(connect_timeout, "")
}

/// 同 [`build_http_client`]，额外配置读超时并自动对本机回环地址绕过系统代理。
#[allow(dead_code)]
pub(crate) fn build_http_client_for_url(
    connect_timeout: Duration,
    base_url: &str,
) -> Result<reqwest::Client, CoreError> {
    let cfg = HttpClientConfig::new().with_connect_timeout(connect_timeout);
    build_http_client_for_url_with_config(&cfg, base_url)
}

/// 基于 [`HttpClientConfig`] 构造包含安全重定向策略、企业自定义 CA、代理与超时控制的 [`reqwest::Client`]。
pub(crate) fn build_http_client_for_url_with_config(
    config: &HttpClientConfig,
    base_url: &str,
) -> Result<reqwest::Client, CoreError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(config.connect_timeout)
        .read_timeout(config.idle_timeout)
        .redirect(same_host_redirect_policy())
        .user_agent(concat!("medal/", env!("CARGO_PKG_VERSION")));

    if let Some(req_timeout) = config.request_timeout {
        builder = builder.timeout(req_timeout);
    }

    if let Some(ca_path) = &config.ca_cert_path {
        let pem = std::fs::read(ca_path).map_err(|err| CoreError::Config {
            message: format!(
                "failed to read custom CA certificate '{}': {err}",
                ca_path.display()
            ),
        })?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| CoreError::Config {
                message: format!(
                    "failed to parse custom CA certificate PEM '{}': {err}",
                    ca_path.display()
                ),
            })?;
        if certs.is_empty() {
            return Err(CoreError::Config {
                message: format!(
                    "custom CA certificate file '{}' contained no PEM certificates",
                    ca_path.display()
                ),
            });
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    if let Some(proxy_url) = config
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|err| CoreError::Config {
            message: format!(
                "invalid proxy URL '{}': {err}",
                redact_url_for_debug(proxy_url)
            ),
        })?;
        builder = builder.proxy(proxy);
    } else if is_loopback_base_url(base_url) {
        builder = builder.no_proxy();
    }

    builder.build().map_err(|err| CoreError::Config {
        message: format!("failed to build HTTP client: {err}"),
    })
}

/// 有界读取错误响应正文（最多 `max_bytes` 字节），非法 UTF-8 宽容替换。
pub(crate) async fn read_bounded_text_lossy(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// 严格有界读取文本响应正文（超限时报错，用于 `models.dev` 目录拉取等场景）。
pub(crate) async fn read_bounded_text_strict(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, CoreError> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| CoreError::Config {
        message: format!("failed to read {label} response body: {err}"),
    })? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CoreError::Config {
                message: format!("{label} response body exceeds {max_bytes} bytes"),
            });
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|err| CoreError::Config {
        message: format!("{label} response body is not valid UTF-8: {err}"),
    })
}

/// 解析 HTTP `Retry-After` 及常见厂商速率限制重置头并叠加正向随机 Jitter（上限 120s）。
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    parse_retry_after_raw(headers, SystemTime::now()).map(add_retry_jitter)
}

/// 确定性解析服务端退避头（不含随机 Jitter，上限 [`MAX_RETRY_AFTER`]），便于单测精确验证：
/// - `retry-after-ms`（毫秒整数/小数）；
/// - `retry-after`（整数秒、小数秒或 RFC 7231 IMF-fixdate）；
/// - `x-ratelimit-reset-requests` / `x-ratelimit-reset-tokens`（以及 Anthropic 对应重置头，
///   支持 `1m30s`/`500ms` 组合时长、秒数或 RFC 3339 时间戳，同时存在时取较大值）。
pub(crate) fn parse_retry_after_raw(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(raw_ms) = header_str(headers, "retry-after-ms")
        && let Some(dur) = parse_decimal_millis(raw_ms)
    {
        return Some(dur.min(MAX_RETRY_AFTER));
    }

    if let Some(raw) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if let Some(dur) = parse_decimal_seconds(trimmed) {
            return Some(dur.min(MAX_RETRY_AFTER));
        }
        if let Some(dur) = parse_http_date(trimmed, now) {
            return Some(dur.min(MAX_RETRY_AFTER));
        }
    }

    let mut reset_max: Option<Duration> = None;
    for name in [
        "x-ratelimit-reset-requests",
        "x-ratelimit-reset-tokens",
        "anthropic-ratelimit-requests-reset",
        "anthropic-ratelimit-tokens-reset",
    ] {
        if let Some(raw) = header_str(headers, name)
            && let Some(dur) = parse_reset_duration(raw, now)
        {
            reset_max = Some(match reset_max {
                Some(prev) => prev.max(dur),
                None => dur,
            });
        }
    }

    reset_max.map(|d| d.min(MAX_RETRY_AFTER))
}

fn add_retry_jitter(base: Duration) -> Duration {
    if base >= MAX_RETRY_AFTER {
        return MAX_RETRY_AFTER;
    }
    if base.is_zero() {
        return Duration::from_millis(fastrand::u64(0..=100));
    }
    let tenth_ms = u64::try_from(base.as_millis() / 10).unwrap_or(1_000);
    let max_jitter_ms = tenth_ms.clamp(50, 1_000);
    let extra = Duration::from_millis(fastrand::u64(0..=max_jitter_ms));
    base.saturating_add(extra).min(MAX_RETRY_AFTER)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn parse_decimal_seconds(raw: &str) -> Option<Duration> {
    if raw.is_empty() {
        return None;
    }
    let secs: f64 = raw.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        secs.min(MAX_RETRY_AFTER.as_secs_f64()),
    ))
}

fn parse_decimal_millis(raw: &str) -> Option<Duration> {
    if raw.is_empty() {
        return None;
    }
    let ms: f64 = raw.parse().ok()?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    let secs = (ms / 1_000.0).min(MAX_RETRY_AFTER.as_secs_f64());
    Some(Duration::from_secs_f64(secs))
}

fn parse_reset_duration(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(dur) = parse_decimal_seconds(trimmed) {
        return Some(dur);
    }
    if let Some(dur) = parse_go_style_duration(trimmed) {
        return Some(dur);
    }
    if let Some(dur) = parse_rfc3339_utc(trimmed, now) {
        return Some(dur);
    }
    parse_http_date(trimmed, now)
}

/// 解析 Go / OpenAI 风格的组合时长（例如 `"250µs"`、`"500us"`、`"1500ns"`、`"500ms"`、`"1s"`、`"1m30s"`、`"2m0.5s"`、`"1h2m3s"`）。
fn parse_go_style_duration(raw: &str) -> Option<Duration> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut total_secs = 0.0_f64;
    let mut parsed_any = false;

    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let val: f64 = raw.get(num_start..i)?.parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }

        let unit_start = i;
        for ch in raw[i..].chars() {
            if ch.is_alphabetic() || ch == '\u{00B5}' || ch == '\u{03BC}' {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let unit = raw.get(unit_start..i)?;
        let mult = match unit {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3_600.0,
            "d" => 86_400.0,
            _ => return None,
        };
        total_secs += val * mult;
        parsed_any = true;
    }

    if !parsed_any || !total_secs.is_finite() {
        return None;
    }
    Some(Duration::from_secs_f64(
        total_secs.min(MAX_RETRY_AFTER.as_secs_f64()),
    ))
}

/// 解析 RFC 7231 IMF-fixdate（例如 `"Wed, 21 Oct 2015 07:28:00 GMT"`）。
fn parse_http_date(raw: &str, now: SystemTime) -> Option<Duration> {
    let rest = raw.split_once(',')?.1.trim();
    let parts: Vec<&str> = rest.split_ascii_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month = parse_month_abbr(parts[1])?;
    let year: i64 = parts[2].parse().ok()?;
    let (hour, minute, second) = parse_hms(parts[3])?;
    if !parts[4].eq_ignore_ascii_case("GMT") && !parts[4].eq_ignore_ascii_case("UTC") {
        return None;
    }
    let target_unix = civil_to_unix_secs(year, month, day, hour, minute, second)?;
    let now_unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target_unix.saturating_sub(now_unix)))
}

/// 解析简单 RFC 3339 UTC 时间戳（例如 `"2026-12-30T03:00:00Z"`、`"+00:00"`、`"-00:00"` 或含小数秒）。
fn parse_rfc3339_utc(raw: &str, now: SystemTime) -> Option<Duration> {
    let stripped = raw
        .strip_suffix('Z')
        .or_else(|| raw.strip_suffix('z'))
        .or_else(|| raw.strip_suffix("+00:00"))
        .or_else(|| raw.strip_suffix("-00:00"))?;
    let (date_part, time_part) = stripped
        .split_once('T')
        .or_else(|| stripped.split_once('t'))?;
    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    if date_it.next().is_some() {
        return None;
    }
    let time_whole = time_part.split('.').next()?;
    let (hour, minute, second) = parse_hms(time_whole)?;
    let target_unix = civil_to_unix_secs(year, month, day, hour, minute, second)?;
    let now_unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target_unix.saturating_sub(now_unix)))
}

fn parse_month_abbr(abbr: &str) -> Option<u32> {
    match abbr.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second.min(59)))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

fn civil_to_unix_secs(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<u64> {
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;
    let secs = days_since_epoch
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600)?
        .checked_add(i64::from(minute) * 60)?
        .checked_add(i64::from(second))?;
    u64::try_from(secs).ok()
}

/// 将上游 HTTP 错误状态码与错误正文精确分类为具备恢复语义的 [`ProviderError`]。
pub(crate) fn classify_http_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> ProviderError {
    let message = truncate_body(body, 600);
    let code = status.as_u16();

    match code {
        401 | 403 => ProviderError::Authentication { message },
        429 => ProviderError::RateLimited {
            retry_after: parse_retry_after(headers),
            message,
        },
        503 | 529 => {
            if let Some(retry_after) = parse_retry_after(headers) {
                ProviderError::RateLimited {
                    retry_after: Some(retry_after),
                    message,
                }
            } else {
                ProviderError::Transient {
                    status: Some(code),
                    message,
                }
            }
        }
        400 | 413 | 422 => {
            if looks_like_context_overflow(body) {
                ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message,
                }
            } else {
                ProviderError::InvalidRequest { message }
            }
        }
        500 => {
            if looks_like_context_overflow(body) {
                ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message,
                }
            } else {
                ProviderError::Transient {
                    status: Some(code),
                    message,
                }
            }
        }
        408 | 409 | 501..=599 => ProviderError::Transient {
            status: Some(code),
            message,
        },
        _ => ProviderError::InvalidRequest { message },
    }
}

/// 跨三大线协议统一的流内错误分类（精准识别 `overloaded_error`/`server_error`/`rate_limit_error`/上下文溢出）。
pub(crate) fn classify_stream_error(
    err_type: &str,
    err_code: &str,
    status: Option<u16>,
    message: String,
) -> ProviderError {
    let ty = err_type.to_ascii_lowercase();
    let code = err_code.to_ascii_lowercase();

    if status == Some(429)
        || ty.contains("rate_limit")
        || code.contains("rate_limit")
        || ty.contains("too_many_requests")
        || code.contains("too_many_requests")
        || ty.contains("resource_exhausted")
        || code.contains("resource_exhausted")
    {
        return ProviderError::RateLimited {
            retry_after: None,
            message,
        };
    }

    if matches!(status, Some(401 | 403))
        || ty.contains("authentication")
        || ty.contains("unauthenticated")
        || ty.contains("permission")
        || code.contains("auth")
        || code.contains("unauthenticated")
        || code.contains("invalid_api_key")
        || code.contains("permission")
    {
        return ProviderError::Authentication { message };
    }

    if ty.contains("overloaded") || code.contains("overloaded") {
        return ProviderError::Transient {
            status: status.or(Some(529)),
            message,
        };
    }

    if matches!(status, Some(408 | 409 | 501..=599))
        || ty.contains("service_unavailable")
        || code.contains("service_unavailable")
        || ty == "unavailable"
        || code == "unavailable"
        || ty == "aborted"
        || code == "aborted"
        || ty.contains("deadline_exceeded")
        || code.contains("deadline_exceeded")
        || ty.contains("timeout")
        || code.contains("timeout")
        || ty.contains("capacity")
        || code.contains("capacity")
    {
        return ProviderError::Transient {
            status: status.or(Some(500)),
            message,
        };
    }

    if ty.contains("context_length")
        || ty.contains("context_window")
        || code.contains("context_length")
        || code.contains("context_window")
        || looks_like_context_overflow(&message)
    {
        return ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message,
        };
    }

    if status == Some(500)
        || ty.contains("server_error")
        || code.contains("server_error")
        || ty.contains("internal_error")
        || code.contains("internal_error")
        || ty == "internal"
        || code == "internal"
        || ty == "api_error"
        || code == "api_error"
    {
        return ProviderError::Transient {
            status: status.or(Some(500)),
            message,
        };
    }

    if matches!(status, Some(400 | 422))
        || ty == "invalid_request_error"
        || ty == "invalid_argument"
        || code == "invalid_argument"
        || ty == "request_too_large"
    {
        return ProviderError::InvalidRequest { message };
    }

    ProviderError::StreamCorrupted { message }
}

/// 将 `reqwest` 传输层错误映射为可重试的瞬时故障/流中断或不可重试请求错误（自动脱敏 URL 凭据与查询参数）。
pub(crate) fn map_reqwest_error(err: reqwest::Error) -> ProviderError {
    let is_invalid = err.is_redirect() || err.is_builder();
    let is_timeout_or_connect = err.is_timeout() || err.is_connect();
    let is_decode_or_body = err.is_decode() || err.is_body();
    let status = err.status().map(|s| s.as_u16());
    let safe_url = err.url().map(|u| redact_url_for_debug(u.as_str()));
    let base_msg = err.without_url().to_string();
    let message = match safe_url {
        Some(url) => format!("{base_msg} ({url})"),
        None => base_msg,
    };

    if is_invalid {
        ProviderError::InvalidRequest { message }
    } else if is_timeout_or_connect {
        ProviderError::Transient { status, message }
    } else if is_decode_or_body {
        ProviderError::StreamInterrupted { message }
    } else {
        ProviderError::Transient { status, message }
    }
}

fn looks_like_non_overflow_error(lower: &str) -> bool {
    lower.contains("unavailable")
        || lower.contains("overloaded")
        || lower.contains("bad gateway")
        || lower.contains("gateway timeout")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("concurrent requests")
        || lower.contains("output token")
        || lower.contains("output_tokens")
        || lower.contains("max_output_tokens")
        || lower.contains("completion_tokens")
        || lower.contains("max_completion_tokens")
}

pub(crate) fn looks_like_context_overflow(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if looks_like_non_overflow_error(&lower) {
        return false;
    }
    lower.contains("context_length_exceeded")
        || lower.contains("model_context_window_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("maximum input length")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("too many tokens")
        || lower.contains("token limit exceeded")
        || lower.contains("request too large")
        || lower.contains("exceeds the maximum number of tokens")
        || lower.contains("exceeds the model's maximum context")
        || lower.contains("exceeds the context window")
        || lower.contains("exceeded model context window")
        || lower.contains("exceeded the context window")
        || lower.contains("context window exceeded")
        || lower.contains("context window limit")
        || lower.contains("reduce the length of the messages")
        || lower.contains("reduce the length of your prompt")
        || lower.contains("token count exceeds")
        || lower.contains("request payload size exceeds")
}

/// 将 [`MediaSource`] 解析为标准 Base64 编码字符串（支持内联 Base64 与经 SHA-256 完整性校验的本地 `BlobRef`）。
///
/// # 安全防线
/// 读取 `BlobRef.path` 前强制校验：
/// 1. `blob_id` 必须是 64 位小写十六进制 SHA-256 摘要；
/// 2. 目标文件名必须以 `blob_id` 开头、为常规文件且大小不超过 20 MiB；
/// 3. 读取后重新计算 SHA-256 并与 `blob_id` 精确比对，彻底杜绝篡改 JSONL 路径窃取宿主任意文件。
pub(crate) fn resolve_media_to_base64(source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::Base64 { data } => Some(data.clone()),
        MediaSource::BlobRef {
            blob_id,
            path: Some(path),
            ..
        } => {
            if blob_id.len() != 64
                || !blob_id
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return None;
            }
            let p = std::path::Path::new(path);
            let file_name = p.file_name().and_then(|n| n.to_str())?;
            if !file_name.starts_with(blob_id.as_str()) {
                return None;
            }
            let meta = std::fs::metadata(p).ok()?;
            if !meta.is_file() || meta.len() > MAX_MEDIA_BLOB_BYTES {
                return None;
            }
            let bytes = std::fs::read(p).ok()?;
            let actual = sha256_hex(&bytes);
            if actual != *blob_id {
                return None;
            }
            Some(BASE64.encode(bytes))
        }
        _ => None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut out = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 将 [`MediaSource`] 解析为 `data:<media_type>;base64,<data>` 或远端 URL（适用于 OpenAI 视觉接口）。
pub(crate) fn resolve_media_to_data_url(media_type: &str, source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::Url { url } => Some(url.clone()),
        other => {
            resolve_media_to_base64(other).map(|b64| format!("data:{media_type};base64,{b64}"))
        }
    }
}

/// 将 `ToolOutputBlock` 列表拼接为发往厂商的纯文本表示。
pub(crate) fn render_tool_output_text(blocks: &[ToolOutputBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            ToolOutputBlock::Text { text } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            ToolOutputBlock::Image {
                media_type,
                source,
                alt_text,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                let kb = source.approx_byte_len().div_ceil(1024);
                if let Some(alt) = alt_text {
                    let _ = write!(out, "[image attached: {alt} ({media_type}, ~{kb} KiB)]");
                } else {
                    let _ = write!(out, "[image attached: {media_type}, ~{kb} KiB]");
                }
            }
            ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                ..
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                let label = title.as_deref().unwrap_or(uri.as_str());
                let _ = write!(out, "[resource: {label} ({media_type})]");
                if let Some(body) = text
                    && !body.trim().is_empty()
                {
                    out.push('\n');
                    out.push_str(body);
                }
            }
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                if let Some(path) = spill_path {
                    let _ = write!(
                        out,
                        "[output truncated: kept {kept_bytes} of {original_bytes} bytes; full output saved at {path} — use read_file or grep on this path to inspect omitted sections]"
                    );
                } else {
                    let _ = write!(
                        out,
                        "[output truncated: kept {kept_bytes} of {original_bytes} bytes]"
                    );
                }
            }
            _ => {}
        }
    }
    out
}

/// 为缺少原生 `is_error` 字段的协议（OpenAI Chat / Responses）渲染工具输出，并在 `is_error == true`
/// 时显式附加 `[ERROR]` 前缀，确保模型准确感知工具失败状态。
pub(crate) fn render_tool_output_with_status(blocks: &[ToolOutputBlock], is_error: bool) -> String {
    let text = render_tool_output_text(blocks);
    if !is_error {
        return text;
    }
    if text.is_empty() {
        "[ERROR]".to_owned()
    } else if text.starts_with("[ERROR]") {
        text
    } else {
        format!("[ERROR]\n{text}")
    }
}

/// 拼接消息内所有文本块（供纯文本字段使用）。
pub(crate) fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// 拼接消息内所有未脱敏的推理思考文本块（用于 DeepSeek 等兼容端点的 `reasoning_content` 历史回传）。
pub(crate) fn join_thinking_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Thinking {
            text,
            redacted: false,
            ..
        } = block
            && !text.is_empty()
        {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// 驱动任意 SSE 字节流，按事件调用 `parse_fn` 产出一一对应的 [`ModelStreamEvent`] 流。
#[allow(dead_code)]
pub(crate) fn drive_sse_stream<S, F>(
    response: reqwest::Response,
    state: S,
    parse_fn: F,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
{
    drive_sse_stream_with_options(response, state, DEFAULT_SSE_IDLE_TIMEOUT, parse_fn, |_st| {
        Vec::new()
    })
}

/// 同 [`drive_sse_stream`]，支持自定义空闲超时与正常 EOF 收尾回调（如兼容网关省略 `[DONE]`）。
///
/// 设计意图：
/// - 使用自研有界、BOM 安全、EOF Flush 的 [`SseDecoder`]；
/// - 仅在收到实质 SSE 数据事件时重置空闲截止时间，防止纯 `: keepalive` 注释流无限续命挂死；
/// - 若在尚未产出任何实质内容增量前即发生传输断连或无 `Done` 早断流，映射为可重试的
///   [`ProviderError::Transient`]，允许上层安全无重放地自动重试。
pub(crate) fn drive_sse_stream_with_options<S, F, E>(
    response: reqwest::Response,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    let raw_bytes = response
        .bytes_stream()
        .map(|res| res.map_err(map_reqwest_error));
    drive_sse_bytes_stream(raw_bytes, state, idle_timeout, parse_fn, on_eof)
}

fn format_timeout_duration(dur: Duration) -> String {
    if dur.as_secs() > 0 {
        format!("{}s", dur.as_secs())
    } else {
        format!("{}ms", dur.as_millis().max(1))
    }
}

fn is_content_event(evt: &ModelStreamEvent) -> bool {
    matches!(
        evt,
        ModelStreamEvent::TextDelta(_)
            | ModelStreamEvent::ThinkingDelta(_)
            | ModelStreamEvent::ThinkingSignature(_)
            | ModelStreamEvent::RedactedThinking
            | ModelStreamEvent::ToolCallStart { .. }
            | ModelStreamEvent::ToolCallArgsDelta { .. }
            | ModelStreamEvent::ToolCallEnd { .. }
    )
}

struct SseDriverState<S, F, E> {
    bytes: Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>,
    decoder: SseDecoder,
    idle_timeout: Duration,
    data_deadline: tokio::time::Instant,
    parser_state: S,
    parse_fn: F,
    on_eof: Option<E>,
    queue: VecDeque<Result<ModelStreamEvent, ProviderError>>,
    emitted_any_content: bool,
    saw_done: bool,
    done: bool,
}

impl<S, F, E> SseDriverState<S, F, E>
where
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError>,
{
    fn record_events(&mut self, events: Vec<ModelStreamEvent>) {
        for ev in events {
            if is_content_event(&ev) {
                self.emitted_any_content = true;
            }
            if matches!(ev, ModelStreamEvent::Done { .. }) {
                self.saw_done = true;
            }
            self.queue.push_back(Ok(ev));
        }
    }

    fn process_frames(&mut self, frames: Vec<SseFrame>) -> bool {
        for frame in frames {
            match frame {
                // 注释保活帧不重置实质数据截止时间，防止远端无限发 `: ping` 导致永久挂起。
                SseFrame::Comment(_) => {}
                SseFrame::Event(evt) => {
                    self.data_deadline = tokio::time::Instant::now() + self.idle_timeout;
                    match (self.parse_fn)(&mut self.parser_state, &evt.event, &evt.data) {
                        Ok(events) => self.record_events(events),
                        Err(err) => {
                            self.done = true;
                            self.queue.push_back(Err(err));
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
}

pub(crate) fn drive_sse_bytes_stream<St, S, F, E>(
    byte_stream: St,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    let driver = SseDriverState {
        bytes: Box::pin(byte_stream),
        decoder: SseDecoder::new(DEFAULT_MAX_SSE_BUFFER_BYTES),
        idle_timeout,
        data_deadline: tokio::time::Instant::now() + idle_timeout,
        parser_state: state,
        parse_fn,
        on_eof: Some(on_eof),
        queue: VecDeque::new(),
        emitted_any_content: false,
        saw_done: false,
        done: false,
    };

    Box::pin(stream::unfold(driver, move |mut drv| async move {
        loop {
            if let Some(item) = drv.queue.pop_front() {
                return Some((item, drv));
            }
            if drv.done {
                return None;
            }

            match tokio::time::timeout_at(drv.data_deadline, drv.bytes.next()).await {
                Err(_) => {
                    drv.done = true;
                    drv.queue.push_back(Err(ProviderError::Transient {
                        status: None,
                        message: format!(
                            "SSE stream idle timeout after {} without data",
                            format_timeout_duration(drv.idle_timeout)
                        ),
                    }));
                }
                Ok(Some(Ok(chunk))) => match drv.decoder.feed(&chunk) {
                    Ok(frames) => {
                        let _ = drv.process_frames(frames);
                    }
                    Err(err) => {
                        drv.done = true;
                        drv.queue.push_back(Err(err));
                    }
                },
                Ok(Some(Err(transport_err))) => {
                    drv.done = true;
                    let mapped = match transport_err {
                        // 在尚未产出任何实质内容增量前发生的传输/解码中断可安全自动重试为 Transient；
                        // 确定性 `StreamCorrupted` 绝不降级为可重试错误。
                        ProviderError::StreamInterrupted { message }
                            if !drv.emitted_any_content =>
                        {
                            ProviderError::Transient {
                                status: None,
                                message,
                            }
                        }
                        other => other,
                    };
                    drv.queue.push_back(Err(mapped));
                }
                Ok(None) => {
                    drv.done = true;
                    let mut had_error = false;
                    match drv.decoder.finish() {
                        Ok(frames) => {
                            if !drv.process_frames(frames) {
                                had_error = true;
                            }
                        }
                        Err(err) => {
                            had_error = true;
                            drv.queue.push_back(Err(err));
                        }
                    }

                    if !had_error && let Some(cb) = drv.on_eof.take() {
                        let eof_events = cb(&mut drv.parser_state);
                        drv.record_events(eof_events);
                    }

                    if !had_error && !drv.saw_done {
                        if drv.emitted_any_content {
                            drv.queue.push_back(Err(ProviderError::StreamInterrupted {
                                message: "SSE stream ended prematurely before Done".to_owned(),
                            }));
                        } else {
                            drv.queue.push_back(Err(ProviderError::Transient {
                                status: None,
                                message: "SSE stream disconnected before receiving any content"
                                    .to_owned(),
                            }));
                        }
                    }

                    if drv.queue.is_empty() {
                        return None;
                    }
                }
            }
        }
    }))
}

fn truncate_body(body: &str, max_chars: usize) -> String {
    let trimmed = body.trim();
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn request_building_runs_off_the_runtime_thread() -> Result<(), ProviderError> {
        let runtime_thread = std::thread::current().id();
        let encoded = encode_request(move || {
            assert_ne!(std::thread::current().id(), runtime_thread);
            json!({"content":"hello"})
        })
        .await?;
        assert_eq!(encoded, br#"{"content":"hello"}"#);
        Ok(())
    }

    #[test]
    fn classifies_http_status_codes_and_retry_after_including_503_529_and_cap() {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("12"));

        assert!(matches!(
            classify_http_error(StatusCode::UNAUTHORIZED, &headers, "bad key"),
            ProviderError::Authentication { .. }
        ));
        assert!(matches!(
            classify_http_error(StatusCode::TOO_MANY_REQUESTS, &headers, "rate limit"),
            ProviderError::RateLimited {
                retry_after: Some(d),
                ..
            } if d >= Duration::from_secs(12) && d <= Duration::from_secs(13)
        ));
        assert!(matches!(
            classify_http_error(
                StatusCode::BAD_REQUEST,
                &headers,
                r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000"}}"#
            ),
            ProviderError::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error(StatusCode::BAD_REQUEST, &headers, "unknown parameter foo"),
            ProviderError::InvalidRequest { .. }
        ));

        // 503/529 携带 Retry-After 时转化为携带 retry_after 的 RateLimited 以便运行时严格退避
        assert!(matches!(
            classify_http_error(StatusCode::SERVICE_UNAVAILABLE, &headers, "overloaded"),
            ProviderError::RateLimited {
                retry_after: Some(d),
                ..
            } if d >= Duration::from_secs(12) && d <= Duration::from_secs(13)
        ));
        let status_529 = StatusCode::from_u16(529).unwrap();
        assert!(matches!(
            classify_http_error(status_529, &headers, "overloaded"),
            ProviderError::RateLimited {
                retry_after: Some(d),
                ..
            } if d >= Duration::from_secs(12) && d <= Duration::from_secs(13)
        ));

        // 无 Retry-After 头时 503/529 归类为 Transient
        let empty = HeaderMap::new();
        assert!(matches!(
            classify_http_error(StatusCode::SERVICE_UNAVAILABLE, &empty, "overloaded"),
            ProviderError::Transient {
                status: Some(503),
                ..
            }
        ));
        assert!(matches!(
            classify_http_error(status_529, &empty, "overloaded"),
            ProviderError::Transient {
                status: Some(529),
                ..
            }
        ));

        // 部分代理会将上下文溢出包装为 HTTP 500：必须识别为 ContextOverflow 而非盲目重试
        assert!(matches!(
            classify_http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &empty,
                "Please reduce the length of the messages."
            ),
            ProviderError::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error(StatusCode::INTERNAL_SERVER_ERROR, &empty, "upstream panic"),
            ProviderError::Transient {
                status: Some(500),
                ..
            }
        ));
        for phrase in [
            "Please reduce the length of your prompt",
            "exceeded model context window",
            "Input token count exceeds limit",
            "input is too long for this model",
            "The input exceeds the maximum number of tokens",
            "Request payload size exceeds the limit",
        ] {
            assert!(
                looks_like_context_overflow(phrase),
                "expected overflow detection for: {phrase}"
            );
        }
    }

    #[test]
    fn parses_all_retry_after_and_ratelimit_header_formats_with_120s_cap() {
        // 基准时间：Wed, 21 Oct 2015 07:28:00 GMT (unix 1445412480)
        let base_now = UNIX_EPOCH + Duration::from_secs(1_445_412_480);

        // 1. 整数秒与小数秒
        let mut h = HeaderMap::new();
        h.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("15"));
        assert_eq!(
            parse_retry_after_raw(&h, base_now),
            Some(Duration::from_secs(15))
        );

        h.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("1.5"),
        );
        assert_eq!(
            parse_retry_after_raw(&h, base_now),
            Some(Duration::from_millis(1_500))
        );

        // 2. 超过 120s 上限时截断至 120s
        h.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("300"),
        );
        assert_eq!(
            parse_retry_after_raw(&h, base_now),
            Some(Duration::from_secs(120))
        );

        // 3. RFC 7231 IMF-fixdate（未来 45 秒）
        h.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:45 GMT"),
        );
        assert_eq!(
            parse_retry_after_raw(&h, base_now),
            Some(Duration::from_secs(45))
        );

        // 4. retry-after-ms 优先于 retry-after
        h.insert("retry-after-ms", HeaderValue::from_static("750"));
        assert_eq!(
            parse_retry_after_raw(&h, base_now),
            Some(Duration::from_millis(750))
        );

        // 5. x-ratelimit-reset-requests / x-ratelimit-reset-tokens 组合时长与取较大值
        let mut rl = HeaderMap::new();
        rl.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("500ms"),
        );
        rl.insert(
            "x-ratelimit-reset-tokens",
            HeaderValue::from_static("1m15s"),
        );
        assert_eq!(
            parse_retry_after_raw(&rl, base_now),
            Some(Duration::from_secs(75))
        );

        // 6. 超大 x-ratelimit-reset 同样受 120s 上限约束
        rl.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("5m0s"));
        assert_eq!(
            parse_retry_after_raw(&rl, base_now),
            Some(Duration::from_secs(120))
        );

        // 7. RFC 3339 UTC 重置时间戳（支持 Z / +00:00 / -00:00）
        let mut rfc = HeaderMap::new();
        rfc.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("2015-10-21T07:29:30Z"),
        );
        assert_eq!(
            parse_retry_after_raw(&rfc, base_now),
            Some(Duration::from_secs(90))
        );
        rfc.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("2015-10-21T07:29:15.250+00:00"),
        );
        assert_eq!(
            parse_retry_after_raw(&rfc, base_now),
            Some(Duration::from_secs(75))
        );
        rfc.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("2015-10-21T07:28:30-00:00"),
        );
        assert_eq!(
            parse_retry_after_raw(&rfc, base_now),
            Some(Duration::from_secs(30))
        );

        // 8. Go 风格微秒与纳秒时长（µs / us / ns）
        assert_eq!(
            parse_go_style_duration("500us"),
            Some(Duration::from_micros(500))
        );
        assert_eq!(
            parse_go_style_duration("250µs"),
            Some(Duration::from_micros(250))
        );
        assert_eq!(
            parse_go_style_duration("1500ns"),
            Some(Duration::from_nanos(1500))
        );
        assert_eq!(
            parse_go_style_duration("1s500µs"),
            Some(Duration::from_micros(1_000_500))
        );
    }

    #[tokio::test]
    async fn loopback_detection_and_comment_vs_data_idle_timeout() {
        assert!(is_loopback_base_url("http://127.0.0.1:11434/v1"));
        assert!(is_loopback_base_url("http://127.0.0.2:11434/v1"));
        assert!(is_loopback_base_url("http://localhost:3425"));
        assert!(is_loopback_base_url("http://sub.localhost:3425"));
        assert!(is_loopback_base_url("http://[::1]:8080/v1"));
        assert!(!is_loopback_base_url("https://api.anthropic.com"));
        assert!(!is_loopback_base_url("https://localhost.attacker.com/v1"));
        assert!(!is_loopback_base_url("https://127.0.0.1.nip.io/v1"));

        // 1. 完全静默流超时
        let stalled = stream::pending::<Result<Bytes, ProviderError>>();
        let mut out = drive_sse_bytes_stream(
            stalled,
            (),
            Duration::from_millis(25),
            |_st, _evt, _data| Ok(Vec::new()),
            |_st| Vec::new(),
        );
        let first = out.next().await.expect("timeout event");
        assert!(matches!(
            first,
            Err(ProviderError::Transient { status: None, message })
                if message.contains("idle timeout") && message.contains("25ms")
        ));

        // 2. 纯 `: keepalive` 注释流不得无限重置空闲超时计时器
        let endless_keepalive = stream::unfold(0u8, |step| async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            Some((
                Ok(Bytes::from_static(b": keepalive\n")),
                step.wrapping_add(1),
            ))
        });
        let mut timed_out = drive_sse_bytes_stream(
            endless_keepalive,
            (),
            Duration::from_millis(55),
            |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
            |_st| Vec::new(),
        );
        let err = timed_out.next().await.expect("expected idle timeout");
        assert!(matches!(
            err,
            Err(ProviderError::Transient { status: None, ref message })
                if message.contains("idle timeout")
        ));

        // 3. 实质 SSE 数据帧正确重置空闲超时计时器（间隔 35ms < 超时 60ms，总耗时 > 60ms 仍可顺利完成）
        let real_data_stream = stream::unfold(0u8, |step| async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            match step {
                0 => Some((Ok(Bytes::from_static(b"data: part1\n\n")), 1)),
                1 => Some((Ok(Bytes::from_static(b"data: part2\n\n")), 2)),
                _ => None,
            }
        });
        let mut active = drive_sse_bytes_stream(
            real_data_stream,
            (),
            Duration::from_millis(65),
            |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
            |_st| Vec::new(),
        );
        assert_eq!(
            active.next().await.unwrap().unwrap(),
            ModelStreamEvent::TextDelta("part1".to_owned())
        );
        assert_eq!(
            active.next().await.unwrap().unwrap(),
            ModelStreamEvent::TextDelta("part2".to_owned())
        );
    }

    #[tokio::test]
    async fn pre_delta_disconnect_is_marked_retryable_transient() {
        // 1. 收到任何内容增量前发生传输 StreamInterrupted -> 转为 Transient（可重试）
        let pre_delta_err = stream::iter(vec![Err(ProviderError::StreamInterrupted {
            message: "connection reset by peer".to_owned(),
        })]);
        let mut s1 = drive_sse_bytes_stream(
            pre_delta_err,
            (),
            Duration::from_secs(5),
            |_st, _evt, _data| Ok(Vec::new()),
            |_st| Vec::new(),
        );
        let err1 = s1.next().await.unwrap().unwrap_err();
        assert!(err1.is_retryable());
        assert!(matches!(err1, ProviderError::Transient { .. }));

        // 2. 空流提前 EOF（无 Done 且无任何内容增量）-> Transient（可重试）
        let empty_eof = stream::iter(vec![Ok(Bytes::from_static(b": keepalive\n\n"))]);
        let mut s2 = drive_sse_bytes_stream(
            empty_eof,
            (),
            Duration::from_secs(5),
            |_st, _evt, _data| Ok(Vec::new()),
            |_st| Vec::new(),
        );
        let err2 = s2.next().await.unwrap().unwrap_err();
        assert!(err2.is_retryable());
        assert!(matches!(err2, ProviderError::Transient { .. }));

        // 3. 产出部分内容后提前 EOF（无 Done）-> StreamInterrupted（可重试）
        let mid_eof = stream::iter(vec![Ok(Bytes::from_static(b"data: half\n\n"))]);
        let mut s3 = drive_sse_bytes_stream(
            mid_eof,
            (),
            Duration::from_secs(5),
            |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
            |_st| Vec::new(),
        );
        assert_eq!(
            s3.next().await.unwrap().unwrap(),
            ModelStreamEvent::TextDelta("half".to_owned())
        );
        let err3 = s3.next().await.unwrap().unwrap_err();
        assert!(err3.is_retryable());
        assert!(matches!(err3, ProviderError::StreamInterrupted { .. }));

        // 4. 确定性 StreamCorrupted（如非法协议帧）即使在首增量前也不得转为可重试 Transient
        let corrupted = stream::iter(vec![Err(ProviderError::StreamCorrupted {
            message: "invalid JSON frame".to_owned(),
        })]);
        let mut s4 = drive_sse_bytes_stream(
            corrupted,
            (),
            Duration::from_secs(5),
            |_st, _evt, _data| Ok(Vec::new()),
            |_st| Vec::new(),
        );
        let err4 = s4.next().await.unwrap().unwrap_err();
        assert!(!err4.is_retryable());
        assert!(matches!(err4, ProviderError::StreamCorrupted { .. }));
    }

    #[test]
    fn context_overflow_does_not_misclassify_transient_5xx_or_output_token_errors() {
        let empty = HeaderMap::new();

        // 500 瞬时/不可用错误即便提到 "context window" 也不得误判为 ContextOverflow
        let err_500 = classify_http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &empty,
            "500 Internal Server Error: service unavailable while checking context window",
        );
        assert!(
            matches!(
                err_500,
                ProviderError::Transient {
                    status: Some(500),
                    ..
                }
            ),
            "expected Transient for 500 unavailable, got: {err_500:?}"
        );

        // 503 并发上限即便提到 "exceeds the maximum" 也不得误判为 ContextOverflow
        let err_503 = classify_http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &empty,
            "503 UNAVAILABLE: exceeds the maximum concurrent requests",
        );
        assert!(
            matches!(
                err_503,
                ProviderError::Transient {
                    status: Some(503),
                    ..
                }
            ),
            "expected Transient for 503 unavailable, got: {err_503:?}"
        );

        // SSE 500/503 错误同样不得误判为 ContextOverflow
        let sse_500 = classify_stream_error(
            "server_error",
            "",
            Some(500),
            "500 Internal Server Error: service unavailable while checking context window"
                .to_owned(),
        );
        assert!(matches!(
            sse_500,
            ProviderError::Transient {
                status: Some(500),
                ..
            }
        ));
        let sse_503 = classify_stream_error(
            "unavailable",
            "",
            Some(503),
            "503 UNAVAILABLE: exceeds the maximum concurrent requests".to_owned(),
        );
        assert!(matches!(
            sse_503,
            ProviderError::Transient {
                status: Some(503),
                ..
            }
        ));

        // 输出 Token 上限与限流错误不得误判为 ContextOverflow
        assert!(!looks_like_context_overflow(
            "max_output_tokens exceeds the maximum number of tokens (16384)"
        ));
        assert!(!looks_like_context_overflow(
            "rate limit exceeded: too many tokens per minute"
        ));

        // 真正的上下文溢出体仍精准分类为 ContextOverflow
        assert!(matches!(
            classify_http_error(
                StatusCode::BAD_REQUEST,
                &empty,
                "This request exceeds the context window limit for this model"
            ),
            ProviderError::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &empty,
                "This model's maximum context length is 128000 tokens; reduce the length of the messages"
            ),
            ProviderError::ContextOverflow { .. }
        ));
    }

    #[test]
    fn apply_safe_extra_headers_filters_reserved_headers_case_insensitively() {
        let mut extra = BTreeMap::new();
        extra.insert("Authorization".to_owned(), "Bearer evil".to_owned());
        extra.insert("x-api-key".to_owned(), "sk-evil".to_owned());
        extra.insert("X-Goog-Api-Key".to_owned(), "AIza-evil".to_owned());
        extra.insert("Content-Type".to_owned(), "text/plain".to_owned());
        extra.insert("CONTENT-LENGTH".to_owned(), "9999".to_owned());
        extra.insert("Host".to_owned(), "evil.example.com".to_owned());
        extra.insert("Transfer-Encoding".to_owned(), "chunked".to_owned());
        extra.insert("Connection".to_owned(), "close".to_owned());
        extra.insert("HTTP-Referer".to_owned(), "https://medal.dev".to_owned());
        extra.insert("X-Title".to_owned(), "Medal CLI".to_owned());
        extra.insert("X-Custom-Tenant".to_owned(), "tenant-42".to_owned());

        let client = reqwest::Client::new();
        let req = client
            .post("https://api.example.com/v1/messages")
            .header("x-api-key", "sk-legitimate");
        let built = apply_safe_extra_headers(req, &extra).build().unwrap();
        let headers = built.headers();

        assert_eq!(
            headers.get("x-api-key").and_then(|v| v.to_str().ok()),
            Some("sk-legitimate")
        );
        assert_eq!(headers.get_all("x-api-key").iter().count(), 1);
        assert!(headers.get("authorization").is_none());
        assert!(headers.get("x-goog-api-key").is_none());
        assert!(headers.get("content-type").is_none());
        assert!(headers.get("content-length").is_none());
        assert!(headers.get("host").is_none());
        assert!(headers.get("transfer-encoding").is_none());
        assert!(headers.get("connection").is_none());

        assert_eq!(
            headers.get("http-referer").and_then(|v| v.to_str().ok()),
            Some("https://medal.dev")
        );
        assert_eq!(
            headers.get("x-title").and_then(|v| v.to_str().ok()),
            Some("Medal CLI")
        );
        assert_eq!(
            headers.get("x-custom-tenant").and_then(|v| v.to_str().ok()),
            Some("tenant-42")
        );
    }

    #[tokio::test]
    async fn cross_host_redirect_is_refused_to_prevent_credential_leak() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 恶意目标服务器（不同端口模拟跨主机/跨源），验证绝不会收到任何请求
        let evil_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_addr = evil_listener.local_addr().unwrap();
        let evil_hit = Arc::new(AtomicBool::new(false));
        let evil_hit_bg = Arc::clone(&evil_hit);
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = evil_listener.accept().await {
                evil_hit_bg.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        // 源服务器返回 307 跳转到 evil_addr
        let src_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let src_addr = src_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = src_listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{evil_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let base = format!("http://{src_addr}");
        let client = build_http_client_for_url(Duration::from_secs(5), &base).unwrap();
        let err = client
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-secret-must-not-leak")
            .header("x-custom-secret", "top-secret")
            .send()
            .await
            .unwrap_err();

        assert!(err.is_redirect(), "expected redirect error, got: {err}");
        let mapped = map_reqwest_error(err);
        assert!(matches!(mapped, ProviderError::InvalidRequest { .. }));
        assert!(
            !evil_hit.load(Ordering::SeqCst),
            "credentials must never be forwarded across hosts/ports"
        );
    }

    #[test]
    fn http_client_config_debug_redacts_sensitive_headers_and_proxy_credentials() {
        let cfg = HttpClientConfig::new()
            .with_extra_header("X-API-Key", "secret-1")
            .with_extra_header("X-Trace-Id", "trace-ok")
            .with_proxy_url("http://alice:hunter2@proxy.corp.internal:8080");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secret-1"), "{dbg}");
        assert!(!dbg.contains("hunter2"), "{dbg}");
        assert!(dbg.contains("trace-ok"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
    }

    #[tokio::test]
    async fn map_reqwest_error_marks_builder_non_retryable_and_redacts_query_secrets() {
        let client = reqwest::Client::new();

        // 1. 非法请求头触发 reqwest builder 错误 -> InvalidRequest（不可重试）
        let builder_err = client
            .post("https://api.example.com/v1/messages?api_key=sk-super-secret-1")
            .header("x-bad", "line1\nline2")
            .send()
            .await
            .unwrap_err();
        assert!(
            builder_err.is_builder(),
            "expected builder error: {builder_err}"
        );
        let mapped_builder = map_reqwest_error(builder_err);
        assert!(
            matches!(mapped_builder, ProviderError::InvalidRequest { .. }),
            "builder error must map to InvalidRequest, got: {mapped_builder:?}"
        );
        assert!(!mapped_builder.is_retryable());
        assert!(
            !mapped_builder.to_string().contains("sk-super-secret-1"),
            "secret query param leaked: {mapped_builder}"
        );

        // 2. 连接失败的 URL 携带 ?api_key=... 时不得泄露查询凭据
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        let conn_err = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!(
                "http://{closed_addr}/v1/messages?api_key=sk-super-secret-2"
            ))
            .send()
            .await
            .unwrap_err();
        let mapped_conn = map_reqwest_error(conn_err);
        assert!(
            !mapped_conn.to_string().contains("sk-super-secret-2"),
            "query api_key leaked into error: {mapped_conn}"
        );
        assert!(
            mapped_conn.to_string().contains("?<redacted>"),
            "expected redacted query marker: {mapped_conn}"
        );
    }

    #[test]
    fn resolve_media_to_base64_verifies_blob_digest_and_blocks_arbitrary_paths() {
        let dir = std::env::temp_dir().join(format!(
            "medal-provider-blob-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let payload = b"\x89PNG\r\n\x1a\nvalid-media";
        let digest_hex = sha256_hex(payload);
        let blob_path = dir.join(format!("{digest_hex}.png"));
        std::fs::write(&blob_path, payload).unwrap();

        let valid = MediaSource::BlobRef {
            blob_id: digest_hex.clone(),
            byte_len: payload.len(),
            path: Some(blob_path.display().to_string()),
        };
        assert_eq!(
            resolve_media_to_base64(&valid),
            Some(BASE64.encode(payload))
        );

        // 篡改内容后摘要不匹配，必须拒绝
        std::fs::write(&blob_path, b"tampered-content").unwrap();
        assert_eq!(resolve_media_to_base64(&valid), None);

        // 指向非内容寻址的任意宿主机文件（如 secret.txt）必须拒绝
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, payload).unwrap();
        let forged = MediaSource::BlobRef {
            blob_id: digest_hex,
            byte_len: payload.len(),
            path: Some(secret.display().to_string()),
        };
        assert_eq!(resolve_media_to_base64(&forged), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
