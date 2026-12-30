use crate::auth::{
    AuthStore, mask_api_key, normalize_provider_id, provider_endpoint_matches_official,
};
use medal_protocol::WireProtocol;
/// 当前模型生效凭据的来源说明（用于横幅、`/config` 与 `/doctor` 脱敏展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeySource {
    /// 未找到有效 API Key。
    Missing,
    /// 从 `~/.medal/auth.json` 加载。
    AuthFile {
        /// 提供商标识。
        provider_id: String,
        /// 脱敏后的密钥预览。
        masked: String,
    },
    /// 从环境变量加载。
    EnvVar {
        /// 环境变量名称。
        var_name: String,
        /// 脱敏后的密钥预览。
        masked: String,
    },
    /// 本地或无密钥自定义 OpenAI 兼容网关。
    KeylessLocalGateway,
}

impl ApiKeySource {
    /// 返回适合状态栏与横幅展示的人类可读脱敏描述。
    pub fn summary(&self) -> String {
        match self {
            Self::Missing => "missing".to_owned(),
            Self::AuthFile { masked, .. } => format!("auth.json ({masked})"),
            Self::EnvVar { var_name, masked } => format!("env:{var_name} ({masked})"),
            Self::KeylessLocalGateway => "keyless gateway".to_owned(),
        }
    }
}

/// 只传入凭据决策所需的目录字段，不依赖具体的 Provider 实现。
#[derive(Debug, Clone, Copy)]
pub struct CredentialTarget<'a> {
    pub provider_id: &'a str,
    pub base_url: Option<&'a str>,
    pub protocol: WireProtocol,
    pub env_vars: &'a [String],
    pub local_or_lan: bool,
}

fn resolve_auth_file_credential(
    auth: &AuthStore,
    norm_provider: &str,
    endpoint: Option<&str>,
    catalog_default_base: Option<&str>,
    protocol: WireProtocol,
) -> Option<(Option<String>, ApiKeySource)> {
    let cred = auth.get(norm_provider)?;
    let endpoint_allowed = match cred.base_url() {
        Some(saved_url) => endpoint == Some(saved_url.trim_end_matches('/')),
        None => match norm_provider {
            "openai" | "anthropic" | "deepseek" | "google" | "gemini" => {
                provider_endpoint_matches_official(norm_provider, endpoint)
            }
            _ => {
                let default_trimmed = catalog_default_base.map(|url| url.trim_end_matches('/'));
                endpoint.is_none() || endpoint == default_trimmed
            }
        },
    };
    if !endpoint_allowed {
        return None;
    }
    let resolved_secret = cred
        .resolve_secret()
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(secret) = resolved_secret {
        let masked = match cred {
            crate::auth::StoredCredential::Keychain { .. } => cred.display_mask(),
            crate::auth::StoredCredential::ApiKey { .. } => mask_api_key(&secret),
        };
        return Some((
            Some(secret),
            ApiKeySource::AuthFile {
                provider_id: norm_provider.to_owned(),
                masked,
            },
        ));
    }
    // 读取失败的 Keychain 引用或已绑定自定义端点的无密钥记录均不再回退到环境变量，防止密钥误发。
    if cred.has_secret() {
        return Some((None, ApiKeySource::Missing));
    }
    if cred.base_url().is_some() {
        return Some((
            None,
            if protocol == WireProtocol::AnthropicMessages {
                ApiKeySource::Missing
            } else {
                ApiKeySource::KeylessLocalGateway
            },
        ));
    }
    None
}

pub fn resolve_api_key_with_source(
    configured_env: Option<&str>,
    entry: CredentialTarget<'_>,
    catalog_default_base: Option<&str>,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, ApiKeySource) {
    let lookup = |name: &str| {
        let value = env_lookup(name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())?;
        let source = ApiKeySource::EnvVar {
            var_name: name.to_owned(),
            masked: mask_api_key(&value),
        };
        Some((Some(value), source))
    };
    if let Some(name) = configured_env {
        return lookup(name).unwrap_or((None, ApiKeySource::Missing));
    }

    let endpoint = entry.base_url.map(|url| url.trim_end_matches('/'));
    let norm_provider = normalize_provider_id(entry.provider_id);

    // 1. 优先读取 ~/.medal/auth.json（含系统 Keychain 引用，方便在 TUI 中直接覆盖过期环境变量），并严格做端点隔离。
    if let Some(found) = resolve_auth_file_credential(
        auth,
        &norm_provider,
        endpoint,
        catalog_default_base,
        entry.protocol,
    ) {
        return found;
    }

    // 2. 云厂商原生异步凭据（AWS Bedrock SigV4 / Google Vertex ADC / 本地 Ollama）优先识别。
    if entry.protocol == WireProtocol::OllamaNative {
        return (None, ApiKeySource::KeylessLocalGateway);
    }
    if entry.protocol == WireProtocol::AwsBedrock {
        let has_secret = env_lookup("AWS_SECRET_ACCESS_KEY").is_some_and(|v| !v.trim().is_empty());
        if has_secret && let Some(found) = lookup("AWS_ACCESS_KEY_ID") {
            return found;
        }
    }
    if entry.protocol == WireProtocol::GoogleVertex
        && let Some(found) =
            lookup("GOOGLE_OAUTH_ACCESS_TOKEN").or_else(|| lookup("VERTEX_ACCESS_TOKEN"))
    {
        return found;
    }

    // 3. 官方密钥只用于对应提供商的官方地址，防止凭据泄露给第三方网关。
    let official_vars: Vec<String> = match norm_provider.as_str() {
        "openai" if provider_endpoint_matches_official("openai", endpoint) => {
            vec!["OPENAI_API_KEY".to_owned()]
        }
        "anthropic" if provider_endpoint_matches_official("anthropic", endpoint) => {
            vec!["ANTHROPIC_API_KEY".to_owned()]
        }
        "deepseek" if provider_endpoint_matches_official("deepseek", endpoint) => {
            vec!["DEEPSEEK_API_KEY".to_owned()]
        }
        "google" | "gemini" if provider_endpoint_matches_official(&norm_provider, endpoint) => {
            vec!["GEMINI_API_KEY".to_owned(), "GOOGLE_API_KEY".to_owned()]
        }
        "openai" | "anthropic" | "deepseek" | "google" | "gemini" => Vec::new(),
        _ => {
            let name = crate::auth::env_var_for_provider(&norm_provider);
            let original = catalog_default_base.map(|url| url.trim_end_matches('/'));
            if endpoint.is_some() && endpoint == original && entry.env_vars.contains(&name) {
                vec![name]
            } else {
                Vec::new()
            }
        }
    };
    // 4. 通用回退环境变量。
    if let Some(found) = official_vars
        .iter()
        .find_map(|name| lookup(name))
        .or_else(|| lookup("MEDAL_API_KEY"))
    {
        return found;
    }

    // 4. 非 Anthropic 协议且命中自定义/本地网关时允许无密钥运行。
    let is_keyless_gateway =
        entry.protocol != WireProtocol::AnthropicMessages && entry.local_or_lan;
    let source = if is_keyless_gateway {
        ApiKeySource::KeylessLocalGateway
    } else {
        ApiKeySource::Missing
    };
    (None, source)
}

pub fn summarize_model_auth_status(
    effective: CredentialTarget<'_>,
    source: ApiKeySource,
    saved_cred: Option<&crate::auth::StoredCredential>,
    active_pid: &str,
    has_custom: bool,
    env_name: Option<&str>,
) -> (bool, Option<String>) {
    let norm_provider = normalize_provider_id(effective.provider_id);
    let norm_active = normalize_provider_id(active_pid);
    let (ready, tag) = match source {
        ApiKeySource::AuthFile { .. } => (true, Some("auth.json".to_owned())),
        ApiKeySource::EnvVar { var_name, .. } => {
            if var_name == "MEDAL_API_KEY" && env_name != Some("MEDAL_API_KEY") {
                let ready = norm_provider == norm_active || has_custom;
                let label = if ready {
                    format!("env:{var_name}")
                } else {
                    "no key".to_owned()
                };
                (ready, Some(label))
            } else {
                (true, Some(format!("env:{var_name}")))
            }
        }
        ApiKeySource::KeylessLocalGateway => {
            let saved_keyless = saved_cred.is_some_and(|c| {
                !c.has_secret()
                    && c.base_url().is_some()
                    && effective.base_url.map(|u| u.trim_end_matches('/'))
                        == c.base_url().map(|u| u.trim_end_matches('/'))
            });
            let local_or_lan =
                effective.protocol == WireProtocol::OllamaNative || effective.local_or_lan;
            let ready = saved_keyless || local_or_lan;
            (
                ready,
                Some(if ready {
                    "local gateway".to_owned()
                } else {
                    "no key".to_owned()
                }),
            )
        }
        ApiKeySource::Missing => (false, Some("no key".to_owned())),
    };
    let requires_explicit_base = !matches!(
        norm_provider.as_str(),
        "anthropic"
            | "openai"
            | "deepseek"
            | "google"
            | "gemini"
            | "ollama"
            | "amazon-bedrock"
            | "bedrock"
    );
    if ready && requires_explicit_base && effective.base_url.is_none() {
        (false, Some("no base_url".to_owned()))
    } else {
        (ready, tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::StoredCredential;

    #[test]
    fn unreadable_keychain_entry_on_custom_endpoint_fails_closed() {
        let mut auth = AuthStore::new();
        auth.insert(
            "mygateway",
            StoredCredential::Keychain {
                service: "medal-nonexistent-test-service".to_owned(),
                account: "medal-nonexistent-test-account".to_owned(),
                base_url: Some("https://gw.example.com/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );
        let target = CredentialTarget {
            provider_id: "mygateway",
            base_url: Some("https://gw.example.com/v1"),
            protocol: WireProtocol::OpenAiChat,
            env_vars: &[],
            local_or_lan: false,
        };
        let (key, source) = resolve_api_key_with_source(None, target, None, &auth, &|name| {
            (name == "MEDAL_API_KEY").then(|| "sk-unrelated-fallback".to_owned())
        });
        assert_eq!(key, None);
        assert_eq!(source, ApiKeySource::Missing);
    }

    #[test]
    fn unreadable_keychain_entry_without_base_url_fails_closed_and_env_is_trimmed() {
        let mut auth = AuthStore::new();
        auth.insert(
            "openai",
            StoredCredential::Keychain {
                service: "medal-nonexistent-test-service".to_owned(),
                account: "medal-nonexistent-test-account".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        let target = CredentialTarget {
            provider_id: "OpenAI",
            base_url: Some("https://api.openai.com/v1"),
            protocol: WireProtocol::OpenAiResponses,
            env_vars: &[],
            local_or_lan: false,
        };
        let (key, source) = resolve_api_key_with_source(None, target, None, &auth, &|name| {
            (name == "MEDAL_API_KEY" || name == "OPENAI_API_KEY").then(|| "sk-env\n".to_owned())
        });
        assert_eq!(key, None);
        assert_eq!(source, ApiKeySource::Missing);

        // Env values are trimmed and mixed-case provider_id is normalized in summary.
        let empty_auth = AuthStore::new();
        let (key, source) = resolve_api_key_with_source(None, target, None, &empty_auth, &|name| {
            (name == "OPENAI_API_KEY").then(|| "  sk-trimmed-key\n ".to_owned())
        });
        assert_eq!(key.as_deref(), Some("sk-trimmed-key"));
        let (ready, tag) = summarize_model_auth_status(target, source, None, "openai", false, None);
        assert!(ready);
        assert_eq!(tag.as_deref(), Some("env:OPENAI_API_KEY"));
    }
}
