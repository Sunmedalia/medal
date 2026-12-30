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
    active: Option<&str>,
    first: Option<(Option<&str>, WireProtocol)>,
) -> bool {
    let id = normalize_provider_id(provider);
    let Some(cred) = auth.get(&id) else {
        return active.is_none_or(|value| normalize_provider_id(value) != id);
    };
    let Some((url, protocol)) = first else {
        return false;
    };
    if let (Some(saved), Some(actual)) = (cred.base_url(), url)
        && actual.trim_end_matches('/') != saved.trim_end_matches('/')
    {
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
}
