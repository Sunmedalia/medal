//! 跨厂商共享的 HTTP 客户端构造、重定向安全策略、SSE 驱动与状态码/退避解析辅助模块。

mod error;
mod media;
mod retry_after;
mod sse_driver;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use medal_core::{CoreError, ProviderError};
use serde_json::{Value, json};

pub(crate) use self::error::{
    classify_http_error, classify_stream_error, looks_like_context_overflow, map_reqwest_error,
};
pub(crate) use self::media::{
    join_text_blocks, join_thinking_blocks, render_tool_output_text,
    render_tool_output_with_status, resolve_media_to_base64, resolve_media_to_data_url,
};
pub(crate) use self::retry_after::parse_retry_after;
#[allow(unused_imports)]
pub(crate) use self::retry_after::parse_retry_after_raw;
#[cfg(test)]
pub(crate) use self::sse_driver::drive_sse_bytes_stream;
#[allow(unused_imports)]
pub(crate) use self::sse_driver::{drive_sse_bytes_stream_into, drive_sse_stream};
pub(crate) use self::sse_driver::{
    drive_sse_stream_with_options, drive_sse_stream_with_options_into,
};

/// 请求构造会读取并校验本地 Blob、编码媒体、序列化大段历史，统一交给阻塞线程池。
pub(crate) async fn encode_request(
    build: impl FnOnce() -> Value + Send + 'static,
) -> Result<Vec<u8>, ProviderError> {
    encode_request_bytes(move || serde_json::to_vec(&build())).await
}

/// 直接在阻塞线程池中将借用线协议结构体流式序列化为 JSON 字节（跳过中间 `serde_json::Value` DOM 树）。
pub(crate) async fn encode_request_bytes(
    build: impl FnOnce() -> Result<Vec<u8>, serde_json::Error> + Send + 'static,
) -> Result<Vec<u8>, ProviderError> {
    tokio::task::spawn_blocking(build)
        .await
        .map_err(|err| ProviderError::InvalidRequest {
            message: format!("request preparation task failed: {err}"),
        })?
        .map_err(|err| ProviderError::InvalidRequest {
            message: format!("failed to encode provider request: {err}"),
        })
}

/// 零 DOM 容错字符串字段反序列化（等价于 `Value::as_str()`：仅字符串返回 `Some`，其他类型零分配跳过）。
pub(crate) fn deserialize_opt_string_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptStringVisitor;

    impl<'de> serde::de::Visitor<'de> for OptStringVisitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value (string extracted, others ignored)")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(OptStringVisitor)
}

/// 零分配借用字符串字段反序列化（等价于 `Value::as_str()`：无转义 JSON 字符串直接借用，非字符串跳过）。
pub(crate) fn deserialize_opt_cow_str_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptCowStrVisitor;

    impl<'de> serde::de::Visitor<'de> for OptCowStrVisitor {
        type Value = Option<Cow<'de, str>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value (string extracted, others ignored)")
        }

        fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v)))
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(OptCowStrVisitor)
}

/// 零分配借用字符串包装器（等价于 `Value::as_str()`：无转义 JSON 字符串直接借用，非字符串零分配跳过）。
#[derive(Debug, Default)]
pub(crate) struct LenientCowStr<'a>(pub(crate) Option<Cow<'a, str>>);

impl LenientCowStr<'_> {
    pub(crate) fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl<'de: 'a, 'a> serde::Deserialize<'de> for LenientCowStr<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_opt_cow_str_lenient(deserializer).map(Self)
    }
}

/// 零 DOM 容错非负整数字段反序列化（等价于 `Value::as_u64()`）。
pub(crate) fn deserialize_opt_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptU64Visitor;

    impl<'de> serde::de::Visitor<'de> for OptU64Visitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value (u64 extracted, others ignored)")
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(u64::try_from(v).ok())
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(OptU64Visitor)
}

/// 兼容字符串或数字 `error.code` 的零 DOM 枚举（网关可能返回 `"rate_limit"` 或 `429`）。
#[derive(Debug)]
pub(crate) enum LenientErrorCode<'a> {
    Str(Cow<'a, str>),
    Num(u64),
    Other,
}

impl LenientErrorCode<'_> {
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_ref()),
            Self::Num(_) | Self::Other => None,
        }
    }

    pub(crate) const fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Num(n) => Some(*n),
            Self::Str(_) | Self::Other => None,
        }
    }
}

impl<'de: 'a, 'a> serde::Deserialize<'de> for LenientErrorCode<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CodeVisitor;

        impl<'de> serde::de::Visitor<'de> for CodeVisitor {
            type Value = LenientErrorCode<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("string, integer, or any JSON value")
            }

            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Str(Cow::Borrowed(v)))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Str(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Str(Cow::Owned(v)))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Num(v))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(u64::try_from(v).map_or(LenientErrorCode::Other, LenientErrorCode::Num))
            }

            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Other)
            }

            fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Other)
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Other)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientErrorCode::Other)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientErrorCode::Other)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientErrorCode::Other)
            }
        }

        deserializer.deserialize_any(CodeVisitor)
    }
}

/// 容错嵌套对象包装器：若字段为 JSON 对象则反序列化为 `Some(T)`，若为 `null`/数组/原始值则零分配跳过返回 `None`。
#[derive(Debug)]
pub(crate) struct LenientMap<T>(pub(crate) Option<T>);

impl<T> Default for LenientMap<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for LenientMap<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapOrIgnore<T>(std::marker::PhantomData<T>);

        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for MapOrIgnore<T> {
            type Value = LenientMap<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON object or ignored non-object value")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|val| LenientMap(Some(val)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientMap(None))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientMap(None))
            }
        }

        deserializer.deserialize_any(MapOrIgnore(std::marker::PhantomData))
    }
}

/// 容错数组包装器：若字段为 JSON 数组则反序列化为 `Some(Vec<T>)`，若为 `null`/对象/原始值则零分配跳过返回 `None`。
#[derive(Debug)]
pub(crate) struct LenientSeq<T>(pub(crate) Option<Vec<T>>);

impl<T> Default for LenientSeq<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for LenientSeq<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeqOrIgnore<T>(std::marker::PhantomData<T>);

        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for SeqOrIgnore<T> {
            type Value = LenientSeq<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON array or ignored non-array value")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(16));
                while let Some(elem) = seq.next_element::<T>()? {
                    items.push(elem);
                }
                Ok(LenientSeq(Some(items)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientSeq(None))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientSeq(None))
            }
        }

        deserializer.deserialize_any(SeqOrIgnore(std::marker::PhantomData))
    }
}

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

/// 零克隆规范化 `ToolUse::input` 序列化包装器：合法 JSON 对象直接借用原引用，
/// 非法值流式写成 `{ "_invalid_input": ... }`。
pub(crate) struct NormalizedToolInput<'a>(&'a Value);

impl<'a> NormalizedToolInput<'a> {
    pub(crate) const fn new(input: &'a Value) -> Self {
        Self(input)
    }
}

impl serde::Serialize for NormalizedToolInput<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.is_object() {
            self.0.serialize(serializer)
        } else {
            use serde::ser::SerializeMap;
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("_invalid_input", self.0)?;
            map.end()
        }
    }
}

/// 粗略估算请求 JSON 序列化字节容量，预分配缓冲区以消除 `Vec` 几何倍增重分配。
pub(crate) fn estimate_request_json_capacity(request: &medal_core::ModelRequest) -> usize {
    let mut cap = 512usize.saturating_add(request.system_prompt.len());
    cap = cap.saturating_add(request.tools.len().saturating_mul(256));
    for msg in &request.messages {
        cap = cap.saturating_add(64);
        for block in &msg.content {
            match block {
                medal_protocol::ContentBlock::Text { text } => {
                    cap = cap.saturating_add(text.len().saturating_add(32));
                }
                medal_protocol::ContentBlock::Thinking {
                    text, signature, ..
                } => {
                    let sig_len = signature.as_ref().map_or(0, String::len);
                    cap = cap.saturating_add(text.len().saturating_add(sig_len).saturating_add(64));
                }
                medal_protocol::ContentBlock::ToolUse { name, .. } => {
                    cap = cap.saturating_add(name.len().saturating_add(192));
                }
                medal_protocol::ContentBlock::ToolResult { content, .. } => {
                    cap = cap.saturating_add(96);
                    for item in content {
                        if let medal_protocol::ToolOutputBlock::Text { text } = item {
                            cap = cap.saturating_add(text.len());
                        }
                    }
                }
                medal_protocol::ContentBlock::Image { source, .. }
                | medal_protocol::ContentBlock::Document { source, .. } => {
                    let b64_est = source.approx_byte_len().saturating_mul(4) / 3;
                    cap = cap.saturating_add(b64_est.saturating_add(128));
                }
                _ => {
                    cap = cap.saturating_add(64);
                }
            }
        }
    }
    cap.saturating_add(cap / 8).min(32 * 1024 * 1024)
}

/// 预分配容量并流式序列化为紧凑 JSON 字节（跳过中间 `serde_json::Value` DOM 树）。
pub(crate) fn serialize_json_with_capacity<T: serde::Serialize>(
    cap: usize,
    value: &T,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut buf = Vec::with_capacity(cap);
    serde_json::to_writer(&mut buf, value)?;
    Ok(buf)
}

/// 借用优先的 `join_text_blocks`：单文本块零分配借用，多块回退拼接。
pub(crate) fn join_text_blocks_cow(blocks: &[medal_protocol::ContentBlock]) -> Cow<'_, str> {
    let mut first: Option<&str> = None;
    for block in blocks {
        if let medal_protocol::ContentBlock::Text { text } = block {
            if first.is_some() {
                return Cow::Owned(join_text_blocks(blocks));
            }
            if !text.is_empty() {
                first = Some(text.as_str());
            }
        }
    }
    Cow::Borrowed(first.unwrap_or(""))
}

/// 借用优先的 `join_thinking_blocks`：单非空思考块零分配借用，多块回退拼接。
pub(crate) fn join_thinking_blocks_cow(blocks: &[medal_protocol::ContentBlock]) -> Cow<'_, str> {
    let mut first: Option<&str> = None;
    for block in blocks {
        if let medal_protocol::ContentBlock::Thinking {
            text,
            redacted: false,
            ..
        } = block
            && !text.is_empty()
        {
            if first.is_some() {
                return Cow::Owned(join_thinking_blocks(blocks));
            }
            first = Some(text.as_str());
        }
    }
    Cow::Borrowed(first.unwrap_or(""))
}

/// 借用优先的 `render_tool_output_text`：单纯文本输出块零分配借用。
pub(crate) fn render_tool_output_text_cow(
    blocks: &[medal_protocol::ToolOutputBlock],
) -> Cow<'_, str> {
    match blocks {
        [] => Cow::Borrowed(""),
        [medal_protocol::ToolOutputBlock::Text { text }] => Cow::Borrowed(text.as_str()),
        _ => Cow::Owned(render_tool_output_text(blocks)),
    }
}

/// 借用优先的 `render_tool_output_with_status`：非错误单文本输出零分配借用。
pub(crate) fn render_tool_output_with_status_cow(
    blocks: &[medal_protocol::ToolOutputBlock],
    is_error: bool,
) -> Cow<'_, str> {
    let text = render_tool_output_text_cow(blocks);
    if !is_error {
        return text;
    }
    if text.is_empty() {
        Cow::Borrowed("[ERROR]")
    } else if text.starts_with("[ERROR]") {
        text
    } else {
        Cow::Owned(format!("[ERROR]\n{text}"))
    }
}

/// 借用优先的 `resolve_media_to_base64`：内联 Base64 零克隆借用。
pub(crate) fn resolve_media_to_base64_cow(
    source: &medal_protocol::MediaSource,
) -> Option<Cow<'_, str>> {
    match source {
        medal_protocol::MediaSource::Base64 { data } => Some(Cow::Borrowed(data.as_str())),
        other => resolve_media_to_base64(other).map(Cow::Owned),
    }
}

/// 借用优先的 `resolve_media_to_data_url`：远端 URL 零克隆借用，内联 Base64 单次预分配构造。
pub(crate) fn resolve_media_to_data_url_cow<'a>(
    media_type: &str,
    source: &'a medal_protocol::MediaSource,
) -> Option<Cow<'a, str>> {
    match source {
        medal_protocol::MediaSource::Url { url } => Some(Cow::Borrowed(url.as_str())),
        medal_protocol::MediaSource::Base64 { data } => {
            let mut out = String::with_capacity(13 + media_type.len() + data.len());
            out.push_str("data:");
            out.push_str(media_type);
            out.push_str(";base64,");
            out.push_str(data);
            Some(Cow::Owned(out))
        }
        other => resolve_media_to_base64(other).map(|b64| {
            let mut out = String::with_capacity(13 + media_type.len() + b64.len());
            out.push_str("data:");
            out.push_str(media_type);
            out.push_str(";base64,");
            out.push_str(&b64);
            Cow::Owned(out)
        }),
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
