//! 失效控制与凭据绑定校验。目录获取和模型合并由适配器负责。
use crate::auth::{AuthStore, normalize_provider_id};
use medal_protocol::WireProtocol;
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct DiscoveryVersions {
    generation: u64,
    providers: BTreeMap<String, u64>,
}

impl DiscoveryVersions {
    pub fn current(&self, id: &str) -> (u64, u64) {
        (
            self.generation,
            self.providers
                .get(&normalize_provider_id(id))
                .copied()
                .unwrap_or(0),
        )
    }
    pub fn invalidate(&mut self, id: &str) {
        let version = self.providers.entry(normalize_provider_id(id)).or_default();
        *version = version.wrapping_add(1);
    }
    pub fn invalidate_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.providers.clear();
    }
}

pub fn is_stale(
    auth: &AuthStore,
    provider: &str,
    active: Option<(&str, Option<&str>, WireProtocol)>,
    catalog_default_base: Option<&str>,
    first: Option<(Option<&str>, WireProtocol)>,
) -> bool {
    let id = normalize_provider_id(provider);
    let Some(cred) = auth.get(&id) else {
        let Some((active_id, active_url, active_protocol)) = active else {
            return true;
        };
        if normalize_provider_id(active_id) != id {
            return true;
        }
        let Some((url, protocol)) = first else {
            return false;
        };
        let url_trimmed = url.map(|v| v.trim_end_matches('/'));
        let active_trimmed = active_url.map(|v| v.trim_end_matches('/'));
        return url_trimmed != active_trimmed || protocol != active_protocol;
    };
    let Some((url, protocol)) = first else {
        return false;
    };
    let url_stale = match (cred.base_url(), url) {
        (Some(saved), Some(actual)) => actual.trim_end_matches('/') != saved.trim_end_matches('/'),
        (Some(_), None) => true,
        (None, Some(_))
            if matches!(
                id.as_str(),
                "openai" | "anthropic" | "deepseek" | "google" | "gemini"
            ) =>
        {
            !crate::auth::provider_endpoint_matches_official(&id, url)
        }
        (None, Some(actual)) => catalog_default_base.is_some_and(|default_url| {
            actual.trim_end_matches('/') != default_url.trim_end_matches('/')
        }),
        (None, None) => false,
    };
    if url_stale {
        return true;
    }
    cred.protocol().is_some_and(|saved| saved != protocol)
        && (cred.base_url().is_some()
            || !matches!(id.as_str(), "anthropic" | "openai" | "deepseek"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions_isolate_providers_and_invalidate_after_reload() {
        let mut versions = DiscoveryVersions::default();
        let start = versions.current("openai");
        versions.invalidate("OpenAI");
        assert_ne!(versions.current("openai"), start);
        assert_eq!(versions.current("anthropic"), start);
        versions.invalidate_all();
        assert_ne!(versions.current("openai"), start);
        assert_ne!(versions.current("anthropic"), start);
    }

    #[test]
    fn is_stale_detects_official_and_custom_base_url_transitions() {
        use crate::auth::StoredCredential;

        let mut official_auth = AuthStore::new();
        official_auth.insert(
            "openai",
            StoredCredential::ApiKey {
                key: "sk-test".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        // Official URL matches auth.base_url = None -> fresh
        assert!(!is_stale(
            &official_auth,
            "openai",
            Some((
                "openai",
                Some("https://api.openai.com/v1"),
                WireProtocol::OpenAiChat
            )),
            Some("https://api.openai.com/v1"),
            Some((Some("https://api.openai.com/v1"), WireProtocol::OpenAiChat)),
        ));
        // Custom proxy discovery when auth reverted to official (base_url = None) -> stale
        assert!(is_stale(
            &official_auth,
            "openai",
            Some((
                "openai",
                Some("https://api.openai.com/v1"),
                WireProtocol::OpenAiChat
            )),
            Some("https://api.openai.com/v1"),
            Some((
                Some("https://proxy.example.com/v1"),
                WireProtocol::OpenAiChat
            )),
        ));

        let mut proxy_auth = AuthStore::new();
        proxy_auth.insert(
            "openai",
            StoredCredential::ApiKey {
                key: "sk-test".to_owned(),
                base_url: Some("https://proxy.example.com/v1".to_owned()),
                protocol: None,
            },
        );
        // Saved custom base_url vs discovered None -> stale
        assert!(is_stale(
            &proxy_auth,
            "openai",
            Some((
                "openai",
                Some("https://proxy.example.com/v1"),
                WireProtocol::OpenAiChat
            )),
            Some("https://api.openai.com/v1"),
            Some((None, WireProtocol::OpenAiChat)),
        ));
        // Saved custom base_url vs matching discovered URL (trailing slash normalized) -> fresh
        assert!(!is_stale(
            &proxy_auth,
            "openai",
            Some((
                "openai",
                Some("https://proxy.example.com/v1"),
                WireProtocol::OpenAiChat
            )),
            Some("https://api.openai.com/v1"),
            Some((
                Some("https://proxy.example.com/v1/"),
                WireProtocol::OpenAiChat
            )),
        ));
    }

    #[test]
    fn is_stale_detects_non_core_revert_and_active_env_endpoint_changes() {
        use crate::auth::StoredCredential;

        // Non-core catalog provider reverted from custom proxy to catalog default -> stale
        let mut openrouter_auth = AuthStore::new();
        openrouter_auth.insert(
            "openrouter",
            StoredCredential::ApiKey {
                key: "sk-or".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        assert!(is_stale(
            &openrouter_auth,
            "openrouter",
            None,
            Some("https://openrouter.ai/api/v1"),
            Some((
                Some("https://proxy.example.com/v1"),
                WireProtocol::OpenAiChat
            )),
        ));

        // Env-configured active provider changed base_url or protocol -> stale
        let empty_auth = AuthStore::new();
        assert!(is_stale(
            &empty_auth,
            "openai",
            Some((
                "openai",
                Some("https://new.example.com/v1"),
                WireProtocol::OpenAiChat
            )),
            Some("https://api.openai.com/v1"),
            Some((Some("https://old.example.com/v1"), WireProtocol::OpenAiChat)),
        ));
        assert!(is_stale(
            &empty_auth,
            "openai",
            Some((
                "openai",
                Some("https://new.example.com/v1"),
                WireProtocol::OpenAiResponses
            )),
            Some("https://api.openai.com/v1"),
            Some((Some("https://new.example.com/v1"), WireProtocol::OpenAiChat)),
        ));
    }
}
