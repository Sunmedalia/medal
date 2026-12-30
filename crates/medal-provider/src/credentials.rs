//! 异步凭据提供者抽象（[`CredentialProvider`]）：支持静态密钥、OAuth 短期令牌缓存刷新、
//! Google ADC 与 AWS SigV4 临时会话凭据，并对所有密钥字段强制脱敏 `Debug`。

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use medal_core::ProviderError;
use tokio::sync::Mutex;

/// 单次请求解析后的运行时鉴权凭据（手动实现脱敏 `Debug`，防止密钥进入日志）。
#[derive(Clone, PartialEq, Eq)]
pub enum ResolvedCredential {
    /// `Authorization: Bearer <token>` 令牌。
    Bearer(String),
    /// 自定义 HTTP 请求头密钥（如 `x-api-key`、`x-goog-api-key`、`api-key`）。
    Header {
        /// 请求头名称。
        name: &'static str,
        /// 请求头密钥值。
        value: String,
    },
    /// AWS SigV4 签名所需的短期或长期访问凭据。
    AwsSigV4 {
        /// AWS Access Key ID。
        access_key_id: String,
        /// AWS Secret Access Key。
        secret_access_key: String,
        /// 可选 STS 临时 Session Token。
        session_token: Option<String>,
        /// 目标 AWS 区域（如 `us-east-1`）。
        region: String,
    },
    /// 无需鉴权（例如本地 Ollama / 内网无密钥网关）。
    None,
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer([REDACTED])"),
            Self::Header { name, .. } => f
                .debug_struct("Header")
                .field("name", name)
                .field("value", &"[REDACTED]")
                .finish(),
            Self::AwsSigV4 {
                region,
                session_token,
                ..
            } => f
                .debug_struct("AwsSigV4")
                .field("access_key_id", &"[REDACTED]")
                .field("secret_access_key", &"[REDACTED]")
                .field("has_session_token", &session_token.is_some())
                .field("region", region)
                .finish(),
            Self::None => f.write_str("None"),
        }
    }
}

/// 异步凭据解析与刷新端口：屏蔽静态 API Key、OAuth 刷新、Google ADC 与 AWS STS 差异。
#[async_trait]
pub trait CredentialProvider: Send + Sync + fmt::Debug {
    /// 凭据来源名称（用于错误诊断，不含敏感值）。
    fn name(&self) -> &str;

    /// 返回当前有效的运行时凭据；短期令牌即将过期时由实现负责透明刷新。
    async fn resolve(&self) -> Result<ResolvedCredential, ProviderError>;
}

/// 包装静态凭据的 [`CredentialProvider`] 实现。
#[derive(Debug, Clone)]
pub struct StaticCredential {
    label: String,
    cred: ResolvedCredential,
}

impl StaticCredential {
    /// 构造静态 Bearer Token 凭据。
    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            label: "static-bearer".to_owned(),
            cred: ResolvedCredential::Bearer(token.into()),
        }
    }

    /// 构造静态自定义请求头密钥凭据。
    pub fn header(name: &'static str, value: impl Into<String>) -> Self {
        Self {
            label: format!("static-header:{name}"),
            cred: ResolvedCredential::Header {
                name,
                value: value.into(),
            },
        }
    }

    /// 构造静态 AWS SigV4 凭据。
    pub fn aws(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            label: "static-aws".to_owned(),
            cred: ResolvedCredential::AwsSigV4 {
                access_key_id: access_key_id.into(),
                secret_access_key: secret_access_key.into(),
                session_token,
                region: region.into(),
            },
        }
    }

    /// 构造空凭据（无鉴权本地服务）。
    pub fn none() -> Self {
        Self {
            label: "none".to_owned(),
            cred: ResolvedCredential::None,
        }
    }
}

#[async_trait]
impl CredentialProvider for StaticCredential {
    fn name(&self) -> &str {
        &self.label
    }

    async fn resolve(&self) -> Result<ResolvedCredential, ProviderError> {
        Ok(self.cred.clone())
    }
}

/// 单次异步刷新产出的短期 Bearer 令牌及其有效时长。
#[derive(Clone)]
pub struct ExpiringToken {
    /// 刷新得到的访问令牌。
    pub token: String,
    /// 距离过期的时间间隔。
    pub ttl: Duration,
}

impl fmt::Debug for ExpiringToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExpiringToken")
            .field("token", &"[REDACTED]")
            .field("ttl", &self.ttl)
            .finish()
    }
}

type TokenFetcher = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<ExpiringToken, ProviderError>> + Send>>
        + Send
        + Sync,
>;

struct CachedBearer {
    token: String,
    expires_at: Instant,
}

/// 带提前刷新缓冲与并发单飞锁的短期 OAuth / Bearer 令牌缓存提供者。
pub struct RefreshingBearerCredential {
    label: String,
    refresh_margin: Duration,
    cache: Mutex<Option<CachedBearer>>,
    fetcher: TokenFetcher,
}

impl fmt::Debug for RefreshingBearerCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefreshingBearerCredential")
            .field("label", &self.label)
            .field("refresh_margin", &self.refresh_margin)
            .finish_non_exhaustive()
    }
}

impl RefreshingBearerCredential {
    /// 创建带自动缓存与提前 `refresh_margin` 刷新的短期令牌提供者。
    pub fn new<F, Fut>(label: impl Into<String>, refresh_margin: Duration, fetcher: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ExpiringToken, ProviderError>> + Send + 'static,
    {
        Self {
            label: label.into(),
            refresh_margin,
            cache: Mutex::new(None),
            fetcher: Arc::new(move || Box::pin(fetcher())),
        }
    }
}

#[async_trait]
impl CredentialProvider for RefreshingBearerCredential {
    fn name(&self) -> &str {
        &self.label
    }

    async fn resolve(&self) -> Result<ResolvedCredential, ProviderError> {
        let mut guard = self.cache.lock().await;
        let now = Instant::now();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + self.refresh_margin
        {
            return Ok(ResolvedCredential::Bearer(cached.token.clone()));
        }
        let fresh = (self.fetcher)().await?;
        let token = fresh.token.clone();
        *guard = Some(CachedBearer {
            token: fresh.token,
            expires_at: Instant::now() + fresh.ttl,
        });
        Ok(ResolvedCredential::Bearer(token))
    }
}

/// Google Application Default Credentials（ADC）异步令牌提供者（供 Vertex AI 使用）。
///
/// 按以下优先级获取短期 Bearer 令牌并缓存 45 分钟：
/// 1. 环境变量 `GOOGLE_OAUTH_ACCESS_TOKEN` / `VERTEX_ACCESS_TOKEN`；
/// 2. 调用 `gcloud auth application-default print-access-token` 获取当前 ADC 令牌。
pub struct GoogleAdcCredential {
    inner: RefreshingBearerCredential,
}

impl fmt::Debug for GoogleAdcCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleAdcCredential")
            .finish_non_exhaustive()
    }
}

impl Default for GoogleAdcCredential {
    fn default() -> Self {
        Self::new()
    }
}

impl GoogleAdcCredential {
    /// 创建默认的 Google ADC 令牌提供者。
    pub fn new() -> Self {
        let inner =
            RefreshingBearerCredential::new("google-adc", Duration::from_secs(120), || async {
                fetch_google_adc_token().await
            });
        Self { inner }
    }
}

#[async_trait]
impl CredentialProvider for GoogleAdcCredential {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn resolve(&self) -> Result<ResolvedCredential, ProviderError> {
        self.inner.resolve().await
    }
}

async fn fetch_google_adc_token() -> Result<ExpiringToken, ProviderError> {
    for env_key in ["GOOGLE_OAUTH_ACCESS_TOKEN", "VERTEX_ACCESS_TOKEN"] {
        if let Ok(token) = std::env::var(env_key) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Ok(ExpiringToken {
                    token: trimmed.to_owned(),
                    ttl: Duration::from_secs(45 * 60),
                });
            }
        }
    }

    let output = tokio::process::Command::new("gcloud")
        .args(["auth", "application-default", "print-access-token"])
        .output()
        .await
        .map_err(|err| ProviderError::Authentication {
            message: format!(
                "Vertex AI ADC token unavailable: set GOOGLE_OAUTH_ACCESS_TOKEN or install/login gcloud ({err})"
            ),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ProviderError::Authentication {
            message: format!("gcloud ADC token refresh failed: {}", stderr.trim()),
        });
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if token.is_empty() {
        return Err(ProviderError::Authentication {
            message: "gcloud returned an empty ADC access token".to_owned(),
        });
    }
    Ok(ExpiringToken {
        token,
        ttl: Duration::from_secs(45 * 60),
    })
}

/// 从标准 AWS 环境变量（`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` / `AWS_REGION`）
/// 实时读取 SigV4 凭据的 [`CredentialProvider`]。
#[derive(Debug, Clone)]
pub struct AwsEnvCredential {
    default_region: String,
}

impl AwsEnvCredential {
    /// 创建 AWS 环境变量凭据提供者。
    pub fn new(default_region: impl Into<String>) -> Self {
        Self {
            default_region: default_region.into(),
        }
    }
}

#[async_trait]
impl CredentialProvider for AwsEnvCredential {
    fn name(&self) -> &'static str {
        "aws-env"
    }

    async fn resolve(&self) -> Result<ResolvedCredential, ProviderError> {
        let access_key_id = std::env::var("AWS_ACCESS_KEY_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ProviderError::Authentication {
                message: "AWS_ACCESS_KEY_ID is not set for Bedrock SigV4".to_owned(),
            })?;
        let secret_access_key = std::env::var("AWS_SECRET_ACCESS_KEY")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ProviderError::Authentication {
                message: "AWS_SECRET_ACCESS_KEY is not set for Bedrock SigV4".to_owned(),
            })?;
        let session_token = std::env::var("AWS_SESSION_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.default_region.clone());

        Ok(ResolvedCredential::AwsSigV4 {
            access_key_id,
            secret_access_key,
            session_token,
            region,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn refreshing_bearer_caches_and_refreshes_on_expiry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let provider =
            RefreshingBearerCredential::new("test-oauth", Duration::from_millis(50), move || {
                let c = Arc::clone(&calls_clone);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(ExpiringToken {
                        token: format!("tok-{n}"),
                        ttl: Duration::from_millis(120),
                    })
                }
            });

        let first = provider.resolve().await.unwrap();
        let second = provider.resolve().await.unwrap();
        assert_eq!(first, ResolvedCredential::Bearer("tok-1".to_owned()));
        assert_eq!(second, first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 等待超过有效窗口（120ms - 50ms = 70ms）后触发自动刷新
        tokio::time::sleep(Duration::from_millis(85)).await;
        let third = provider.resolve().await.unwrap();
        assert_eq!(third, ResolvedCredential::Bearer("tok-2".to_owned()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(format!("{third:?}").contains("[REDACTED]"));
    }
}
