//! 独立凭据文件 `~/.medal/auth.json` 管理（类 `pi` 交互式密钥存储、`0600` 权限与日志脱敏）。

use std::collections::BTreeMap;
use std::fmt;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use medal_provider::WireProtocol;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::error::CliError;

const AUTH_STORE_VERSION: u32 = 1;

/// 存储在 `~/.medal/auth.json` 中的提供商凭据结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthStore {
    /// 文件格式版本号（当前为 `1`）。
    pub version: u32,
    /// 按规范化小写提供商标识索引的凭据表。
    pub providers: BTreeMap<String, StoredCredential>,
}

impl Default for AuthStore {
    fn default() -> Self {
        Self {
            version: AUTH_STORE_VERSION,
            providers: BTreeMap::new(),
        }
    }
}

impl AuthStore {
    /// 创建空的凭据存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 规范化提供商键名并查询已保存凭据。
    pub fn get(&self, provider_id: &str) -> Option<&StoredCredential> {
        let key = normalize_provider_id(provider_id);
        self.providers.get(&key)
    }

    /// 空白输入仅能复用原端点的密钥，不能将其重新绑定到另一个地址。
    pub(crate) fn key_for_update(
        &self,
        provider_id: &str,
        key: Option<&str>,
        base_url: Option<&str>,
        is_custom: bool,
    ) -> Result<String, CliError> {
        fn normalize(url: &str) -> &str {
            url.trim_end_matches('/')
        }

        if let Some(new_key) = key.map(str::trim).filter(|v| !v.is_empty()) {
            return Ok(new_key.to_owned());
        }
        if let Some(existing) = self.get(provider_id) {
            if !existing.key().trim().is_empty()
                && existing.base_url().map(normalize) != base_url.map(normalize)
            {
                return Err(CliError::Config(
                    "Base URL changed; enter a new API key or remove the old credential first"
                        .into(),
                ));
            }
            return Ok(existing.key().to_owned());
        }
        if is_custom && base_url.is_some() {
            return Ok(String::new());
        }
        Err(CliError::Parse("API key must not be empty".to_owned()))
    }

    /// 规范化提供商键名并写入或更新凭据。
    pub fn insert(&mut self, provider_id: &str, cred: StoredCredential) {
        let key = normalize_provider_id(provider_id);
        if !key.is_empty() {
            self.providers.insert(key, cred);
        }
    }

    /// 规范化提供商键名并移除凭据；返回是否实际删除了条目。
    pub fn remove(&mut self, provider_id: &str) -> bool {
        let key = normalize_provider_id(provider_id);
        self.providers.remove(&key).is_some()
    }
}

/// 单个提供商的持久化凭据条目（手动实现 `Debug` 防止原始密钥落入日志）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredCredential {
    /// API Key 凭据及可选的自定义端点/协议绑定。
    ApiKey {
        /// API Key 原文（`Debug` 始终输出 `[REDACTED]`）。
        key: String,
        /// 可选绑定的自定义网关 Base URL。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        /// 可选绑定的线协议类型。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<WireProtocol>,
    },
}

impl StoredCredential {
    /// 返回存储的 API Key 原文切片。
    pub fn key(&self) -> &str {
        match self {
            Self::ApiKey { key, .. } => key,
        }
    }

    /// 返回可选绑定的网关 Base URL。
    pub fn base_url(&self) -> Option<&str> {
        match self {
            Self::ApiKey { base_url, .. } => base_url.as_deref(),
        }
    }

    /// 返回可选绑定的线协议。
    pub const fn protocol(&self) -> Option<WireProtocol> {
        match self {
            Self::ApiKey { protocol, .. } => *protocol,
        }
    }
}

impl fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey {
                base_url, protocol, ..
            } => f
                .debug_struct("ApiKey")
                .field("key", &"[REDACTED]")
                .field("base_url", base_url)
                .field("protocol", protocol)
                .finish(),
        }
    }
}

/// `auth.json` 文件在当前系统上的权限合规状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthPermStatus {
    /// 文件尚不存在。
    Missing,
    /// 权限安全（Unix 上仅属主可读写，即 `(mode & 0o077) == 0`）。
    Secure,
    /// Unix 权限过于宽松（对同组或其他用户可见）。
    TooPermissive(u32),
}

/// 返回默认的凭据文件路径（`<medal_home>/auth.json`）。
pub fn default_auth_path(medal_home: &Path) -> PathBuf {
    medal_home.join("auth.json")
}

/// 规范化提供商标识（去除首尾空白并转小写）。
pub fn normalize_provider_id(provider_id: &str) -> String {
    provider_id.trim().to_ascii_lowercase()
}

/// 返回展示用脱敏密钥摘要（如 `sk-ant…9f2a`；过短密钥整体掩码为 `••••`）。
pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let char_count = trimmed.chars().count();
    if char_count <= 10 {
        return "••••".to_owned();
    }
    let prefix: String = trimmed.chars().take(6).collect();
    let suffix: String = trimmed
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

/// 宽松加载 `auth.json`：不存在时返回空存储且无错，损坏或无法读取时返回空存储并附带诊断信息。
pub fn load_auth_store_lenient(path: &Path) -> (AuthStore, Option<String>) {
    // HOME 缺失或为相对路径时，.medal 位于不受信任的当前目录。
    if !path.is_absolute() {
        return (AuthStore::default(), None);
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return (AuthStore::default(), None),
        Err(err) => {
            return (
                AuthStore::default(),
                Some(format!("failed to read '{}': {err}", path.display())),
            );
        }
    };
    if raw.trim().is_empty() {
        return (AuthStore::default(), None);
    }
    match serde_json::from_str::<AuthStore>(&raw) {
        Ok(mut parsed) => {
            let normalized = parsed
                .providers
                .into_iter()
                .map(|(k, v)| (normalize_provider_id(&k), v))
                .filter(|(k, _)| !k.is_empty())
                .collect();
            parsed.providers = normalized;
            if parsed.version == 0 {
                parsed.version = AUTH_STORE_VERSION;
            }
            (parsed, None)
        }
        Err(err) => (
            AuthStore::default(),
            Some(format!("invalid JSON in '{}': {err}", path.display())),
        ),
    }
}

/// 以原子临时文件与 Unix `0600` 权限将凭据存储写入磁盘。
pub fn save_auth_store(path: &Path, store: &AuthStore) -> Result<(), CliError> {
    if !path.is_absolute() {
        return Err(CliError::Config(
            "saving credentials requires an absolute HOME".into(),
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    let parent_existed = parent.exists();
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    if !parent_existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }

    let mut payload = serde_json::to_string_pretty(store)
        .map_err(|err| CliError::Parse(format!("failed to serialize auth store: {err}")))?;
    payload.push('\n');

    let mut tmp = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(payload.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| CliError::Io(err.error))?;
    Ok(())
}

/// 检查 `auth.json` 文件权限是否安全（Unix 下不应开放给同组或其他用户）。
pub fn check_auth_permissions(path: &Path) -> AuthPermStatus {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return AuthPermStatus::Missing,
        Err(_) => return AuthPermStatus::Secure,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            AuthPermStatus::TooPermissive(mode)
        } else {
            AuthPermStatus::Secure
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        AuthPermStatus::Secure
    }
}

/// 将 `auth.json` 权限修复为仅当前用户可读写（Unix `0600`）。
pub fn repair_auth_permissions(path: &Path) -> Result<(), CliError> {
    if !path.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// 返回提供商默认读取的 API Key 环境变量名。
pub fn env_var_for_provider(provider_id: &str) -> String {
    match normalize_provider_id(provider_id).as_str() {
        "anthropic" => "ANTHROPIC_API_KEY".to_owned(),
        "openai" => "OPENAI_API_KEY".to_owned(),
        "deepseek" => "DEEPSEEK_API_KEY".to_owned(),
        other => format!("{}_API_KEY", other.replace('-', "_").to_ascii_uppercase()),
    }
}

/// 判断给定端点是否属于主流直连提供商的官方端点（用于防止官方密钥外泄到第三方 `--base-url`）。
pub fn provider_endpoint_matches_official(provider_id: &str, endpoint: Option<&str>) -> bool {
    let normalized = endpoint.map(|url| url.trim_end_matches('/'));
    match normalize_provider_id(provider_id).as_str() {
        "openai" => matches!(normalized, None | Some("https://api.openai.com/v1")),
        "anthropic" => matches!(normalized, None | Some("https://api.anthropic.com")),
        "deepseek" => matches!(
            normalized,
            None | Some(
                "https://api.deepseek.com"
                    | "https://api.deepseek.com/v1"
                    | "https://api.deepseek.com/anthropic"
            )
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn roundtrip_save_masks_debug_and_handles_corrupted_json() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("medal").join("auth.json");

        assert_eq!(check_auth_permissions(&path), AuthPermStatus::Missing);

        let mut store = AuthStore::new();
        store.insert(
            "Anthropic",
            StoredCredential::ApiKey {
                key: "sk-ant-api03-super-secret-value-9f2a".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        let debug_str = format!("{store:?}");
        assert!(debug_str.contains("[REDACTED]"));
        assert!(!debug_str.contains("super-secret"));

        save_auth_store(&path, &store).unwrap();
        assert_eq!(check_auth_permissions(&path), AuthPermStatus::Secure);

        let (loaded, err) = load_auth_store_lenient(&path);
        assert!(err.is_none());
        let cred = loaded.get("anthropic").unwrap();
        assert_eq!(cred.key(), "sk-ant-api03-super-secret-value-9f2a");
        assert_eq!(mask_api_key(cred.key()), "sk-ant…9f2a");
        assert_eq!(mask_api_key("short"), "••••");
        assert_eq!(mask_api_key("中文测试密钥1234567"), "中文测试密钥…4567");

        // 宽松加载损坏 JSON 返回空与错误信息
        std::fs::write(&path, "{broken json").unwrap();
        let (fallback, load_err) = load_auth_store_lenient(&path);
        assert_eq!(fallback, AuthStore::default());
        assert!(load_err.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn detects_and_repairs_permissive_auth_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_auth_store(&path, &AuthStore::new()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(matches!(
            check_auth_permissions(&path),
            AuthPermStatus::TooPermissive(0o644)
        ));
        repair_auth_permissions(&path).unwrap();
        assert_eq!(check_auth_permissions(&path), AuthPermStatus::Secure);
    }
}
