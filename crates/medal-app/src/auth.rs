//! 独立凭据文件 `~/.medal/auth.json` 管理（`flock` 并发读写锁、`0600` 权限、日志脱敏与可选系统 Keychain 集成）。

use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use fd_lock::RwLock as FdRwLock;
use medal_protocol::WireProtocol;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::error::AppError;

const AUTH_STORE_VERSION: u32 = 1;
const DEFAULT_KEYCHAIN_SERVICE: &str = "medal-cli";

/// 保存或更新提供商凭据与端点参数的请求（供 CLI 与原生客户端共用）。
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderAuthUpdate {
    pub provider_id: String,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub protocol: Option<WireProtocol>,
    pub default_model: Option<String>,
    pub is_custom: bool,
}

impl fmt::Debug for ProviderAuthUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderAuthUpdate")
            .field("provider_id", &self.provider_id)
            .field("is_custom", &self.is_custom)
            .finish_non_exhaustive()
    }
}

/// 校验并清理可选的 HTTP(S) `base_url`：去除首尾空白，非空时必须以 `http://` 或 `https://` 开头。
pub fn validate_http_url(raw: Option<&str>) -> Result<Option<String>, AppError> {
    let cleaned = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref url) = cleaned
        && !url.starts_with("http://")
        && !url.starts_with("https://")
    {
        return Err(AppError::Parse(
            "base_url must start with http:// or https://".to_owned(),
        ));
    }
    Ok(cleaned)
}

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
    pub fn key_for_update(
        &self,
        provider_id: &str,
        key: Option<&str>,
        base_url: Option<&str>,
        is_custom: bool,
    ) -> Result<String, AppError> {
        let cred = self.credential_for_update(provider_id, key, base_url, None, is_custom)?;
        cred.resolve_secret()
    }

    /// 构造更新后的凭据条目：空白密钥在同端点下保留原存储形式（包括 Keychain 引用，不降级明文落盘）。
    pub fn credential_for_update(
        &self,
        provider_id: &str,
        key: Option<&str>,
        base_url: Option<&str>,
        protocol: Option<WireProtocol>,
        is_custom: bool,
    ) -> Result<StoredCredential, AppError> {
        fn normalize(url: &str) -> &str {
            url.trim().trim_end_matches('/')
        }

        let cleaned_url = base_url
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let existing = self.get(provider_id);
        let next_protocol = protocol.or_else(|| existing.and_then(StoredCredential::protocol));

        if let Some(new_key) = key.map(str::trim).filter(|v| !v.is_empty()) {
            return Ok(StoredCredential::ApiKey {
                key: new_key.to_owned(),
                base_url: cleaned_url,
                protocol: next_protocol,
            });
        }
        if let Some(existing) = existing {
            if existing.has_secret() {
                if existing.base_url().map(normalize) != cleaned_url.as_deref().map(normalize) {
                    return Err(AppError::Config(
                        "Base URL changed; enter a new API key or remove the old credential first"
                            .into(),
                    ));
                }
                return Ok(match existing {
                    StoredCredential::ApiKey { key, .. } => StoredCredential::ApiKey {
                        key: key.clone(),
                        base_url: cleaned_url,
                        protocol: next_protocol,
                    },
                    StoredCredential::Keychain {
                        service, account, ..
                    } => StoredCredential::Keychain {
                        service: service.clone(),
                        account: account.clone(),
                        base_url: cleaned_url,
                        protocol: next_protocol,
                    },
                });
            }
            if is_custom && cleaned_url.is_some() {
                return Ok(StoredCredential::ApiKey {
                    key: String::new(),
                    base_url: cleaned_url,
                    protocol: next_protocol,
                });
            }
            return Err(AppError::Parse("API key must not be empty".to_owned()));
        }
        if is_custom && cleaned_url.is_some() {
            return Ok(StoredCredential::ApiKey {
                key: String::new(),
                base_url: cleaned_url,
                protocol: next_protocol,
            });
        }
        Err(AppError::Parse("API key must not be empty".to_owned()))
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
    /// 系统钥匙串（macOS Keychain / Linux Secret Service）凭据引用，`auth.json` 不落盘明文密钥。
    Keychain {
        /// Keychain 服务名（默认 `"medal-cli"`）。
        service: String,
        /// Keychain 账户键名（通常为提供商 ID）。
        account: String,
        /// 可选绑定的自定义网关 Base URL。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        /// 可选绑定的线协议类型。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<WireProtocol>,
    },
}

impl StoredCredential {
    /// 返回存储的 API Key 原文切片（对 [`StoredCredential::Keychain`] 返回空串，需调用 [`Self::resolve_secret`]）。
    pub fn key(&self) -> &str {
        match self {
            Self::ApiKey { key, .. } => key,
            Self::Keychain { .. } => "",
        }
    }

    /// 是否配置了非空密钥（`ApiKey` 非空或 `Keychain` 引用条目）。
    pub fn has_secret(&self) -> bool {
        match self {
            Self::ApiKey { key, .. } => !key.trim().is_empty(),
            Self::Keychain {
                service, account, ..
            } => !service.trim().is_empty() && !account.trim().is_empty(),
        }
    }

    /// 返回适合 UI 展示的脱敏凭据摘要（`ApiKey` 返回掩码，`Keychain` 返回 `keychain:<account>`）。
    pub fn display_mask(&self) -> String {
        match self {
            Self::ApiKey { key, .. } => mask_api_key(key),
            Self::Keychain { account, .. } => format!("keychain:{account}"),
        }
    }

    /// 解析实际密钥值：对 `ApiKey` 直接返回原文，对 `Keychain` 按需向系统钥匙串查询。
    pub fn resolve_secret(&self) -> Result<String, AppError> {
        match self {
            Self::ApiKey { key, .. } => Ok(key.clone()),
            Self::Keychain {
                service, account, ..
            } => load_keychain_secret(service, account)?.ok_or_else(|| {
                AppError::Config(format!("keychain entry '{service}/{account}' not found"))
            }),
        }
    }

    /// 返回可选绑定的网关 Base URL。
    pub fn base_url(&self) -> Option<&str> {
        match self {
            Self::ApiKey { base_url, .. } | Self::Keychain { base_url, .. } => base_url.as_deref(),
        }
    }

    /// 返回可选绑定的线协议。
    pub const fn protocol(&self) -> Option<WireProtocol> {
        match self {
            Self::ApiKey { protocol, .. } | Self::Keychain { protocol, .. } => *protocol,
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
            Self::Keychain {
                service,
                account,
                base_url,
                protocol,
            } => f
                .debug_struct("Keychain")
                .field("service", service)
                .field("account", account)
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

fn auth_lock_path(auth_path: &Path) -> PathBuf {
    let parent = auth_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(".auth.json.lock")
}

fn open_auth_lock_file(auth_path: &Path) -> std::io::Result<FdRwLock<std::fs::File>> {
    let lock_path = auth_lock_path(auth_path);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(FdRwLock::new(file))
}

/// 宽松加载 `auth.json`（带跨进程共享 `flock` 读锁）：不存在时返回空存储且无错，损坏时返回诊断信息。
pub fn load_auth_store_lenient(path: &Path) -> (AuthStore, Option<String>) {
    // HOME 缺失或为相对路径时，.medal 位于不受信任的当前目录。
    if !path.is_absolute() {
        return (AuthStore::default(), None);
    }
    if !path.exists() {
        return (AuthStore::default(), None);
    }
    let mut lock_holder = open_auth_lock_file(path).ok();
    let _shared_guard = lock_holder.as_mut().and_then(|l| l.read().ok());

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
    parse_auth(path, &raw)
}

fn parse_auth(path: &Path, raw: &str) -> (AuthStore, Option<String>) {
    if raw.trim().is_empty() {
        return (AuthStore::default(), None);
    }
    match serde_json::from_str::<AuthStore>(raw) {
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

/// 以排他 `flock` 写锁、原子临时文件与 Unix `0600` 权限将凭据存储写入磁盘。
pub fn save_auth_store(path: &Path, store: &AuthStore) -> Result<(), AppError> {
    write_auth(path, Expected::Any, Some(&serialize_auth(store)?))
}

fn serialize_auth(store: &AuthStore) -> Result<String, AppError> {
    let mut payload = serde_json::to_string_pretty(store)
        .map_err(|err| AppError::Parse(format!("failed to serialize auth store: {err}")))?;
    payload.push('\n');

    Ok(payload)
}

fn read_snapshot(path: &Path) -> Result<Option<String>, AppError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Prepare a credential edit against a single snapshot. Compare both the write
/// and any rollback under the same exclusive lock used by `save_auth_store`.
pub struct AuthEdit {
    path: PathBuf,
    before: Option<String>,
}

impl std::fmt::Debug for AuthEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthEdit(..)")
    }
}
impl AuthEdit {
    pub fn load(path: &Path) -> Result<(AuthStore, Self), AppError> {
        if !path.is_absolute() {
            return Err(AppError::Config(
                "editing credentials requires an absolute HOME".into(),
            ));
        }
        let path = path.to_owned();
        let before = read_snapshot(&path)?;
        let (auth, error) = parse_auth(&path, before.as_deref().unwrap_or_default());
        if let Some(error) = error {
            return Err(AppError::Config(format!(
                "cannot edit auth.json: {error}; run /doctor fix first"
            )));
        }
        Ok((auth, Self { path, before }))
    }
    pub fn prepare(self, store: &AuthStore) -> Result<medal_core::RuntimeWrite, AppError> {
        let Self { path, before } = self;
        let after = serialize_auth(store)?;
        let config_error = |e: AppError| medal_core::CoreError::Config {
            message: e.to_string(),
        };
        Ok(medal_core::RuntimeWrite::new(move || {
            write_auth(&path, Expected::Snapshot(before.as_deref()), Some(&after))
                .map_err(config_error)?;
            Ok(move || {
                write_auth(&path, Expected::Snapshot(Some(&after)), before.as_deref())
                    .map_err(config_error)
            })
        }))
    }
}

#[derive(Clone, Copy)]
enum Expected<'a> {
    Any,
    Snapshot(Option<&'a str>),
}

fn write_auth(path: &Path, expected: Expected<'_>, payload: Option<&str>) -> Result<(), AppError> {
    if !path.is_absolute() {
        return Err(AppError::Config(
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

    let mut lock_file = open_auth_lock_file(path)?;
    let _write_guard = match expected {
        Expected::Any => lock_file.write()?,
        Expected::Snapshot(_) => lock_file.try_write()?,
    };

    if let Expected::Snapshot(expected) = expected {
        let current = read_snapshot(path)?;
        if current.as_deref() != expected {
            return Err(AppError::Config(
                "auth.json changed during update. Retry with fresh credentials".into(),
            ));
        }
    }
    let Some(payload) = payload else {
        std::fs::remove_file(path)?;
        return Ok(());
    };
    let mut tmp = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(payload.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| AppError::Io(err.error))?;
    Ok(())
}

/// 检测当前宿主平台是否具备可用的系统钥匙串后端（macOS Keychain 或 Linux `secret-tool`）。
pub fn system_keychain_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        Path::new("/usr/bin/security").is_file()
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("secret-tool")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// 将指定提供商密钥存入系统钥匙串（macOS Keychain / Linux Secret Service），返回可落盘的引用条目。
pub fn store_keychain_credential(
    provider_id: &str,
    secret: &str,
    base_url: Option<String>,
    protocol: Option<WireProtocol>,
) -> Result<StoredCredential, AppError> {
    let account = normalize_provider_id(provider_id);
    if account.is_empty() {
        return Err(AppError::Parse("provider_id must not be empty".to_owned()));
    }
    store_keychain_secret(DEFAULT_KEYCHAIN_SERVICE, &account, secret)?;
    Ok(StoredCredential::Keychain {
        service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
        account,
        base_url,
        protocol,
    })
}

/// 向操作系统钥匙串写入（或覆盖）一条通用密钥（零 `unsafe`；不通过命令行 argv 暴露明文密钥）。
pub fn store_keychain_secret(service: &str, account: &str, secret: &str) -> Result<(), AppError> {
    if [service, account, secret]
        .iter()
        .any(|s| s.contains('\n') || s.contains('\r') || s.contains('\0'))
    {
        return Err(AppError::Parse(
            "keychain fields must not contain control newlines or NUL bytes".to_owned(),
        ));
    }
    #[cfg(target_os = "macos")]
    {
        use std::process::Stdio;
        // 通过 `/usr/bin/security -i` 的标准输入传递命令，避免 `-w <secret>` 暴露在 `ps` 进程参数中
        let mut child = std::process::Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let line = format_macos_security_add_cmd(service, account, secret);
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(line.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(AppError::Config(format!(
                "macOS Keychain failed to store secret for '{service}/{account}'"
            )));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::process::Stdio;
        let mut child = std::process::Command::new("secret-tool")
            .args([
                "store",
                "--label",
                &format!("medal ({account})"),
                "service",
                service,
                "account",
                account,
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(secret.as_bytes())?;
        }
        let status = child.wait()?;
        if !status.success() {
            return Err(AppError::Config(format!(
                "Linux Secret Service failed to store secret for '{service}/{account}'"
            )));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (service, account, secret);
        Err(AppError::Config(
            "system keychain is not supported on this platform".to_owned(),
        ))
    }
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_security_add_cmd(service: &str, account: &str, secret: &str) -> String {
    fn quote_arg(val: &str) -> String {
        let escaped = val.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
    format!(
        "add-generic-password -U -s {} -a {} -w {}\n",
        quote_arg(service),
        quote_arg(account),
        quote_arg(secret)
    )
}

/// 从操作系统钥匙串读取一条通用密钥；若条目不存在返回 `Ok(None)`。
pub fn load_keychain_secret(service: &str, account: &str) -> Result<Option<String>, AppError> {
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-w", "-s", service, "-a", account])
            .output()?;
        if !output.status.success() {
            return Ok(None);
        }
        let val = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((!val.is_empty()).then_some(val))
    }
    #[cfg(target_os = "linux")]
    {
        let output = std::process::Command::new("secret-tool")
            .args(["lookup", "service", service, "account", account])
            .output()?;
        if !output.status.success() {
            return Ok(None);
        }
        let val = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((!val.is_empty()).then_some(val))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (service, account);
        Ok(None)
    }
}

/// 从操作系统钥匙串删除指定条目。
pub fn delete_keychain_secret(service: &str, account: &str) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", service, "-a", account])
            .status()?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("secret-tool")
            .args(["clear", "service", service, "account", account])
            .status()?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (service, account);
        Ok(())
    }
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
pub fn repair_auth_permissions(path: &Path) -> Result<(), AppError> {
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
        "google" | "gemini" => "GEMINI_API_KEY".to_owned(),
        "azure" => "AZURE_OPENAI_API_KEY".to_owned(),
        "google-vertex" | "vertex" => "GOOGLE_OAUTH_ACCESS_TOKEN".to_owned(),
        "amazon-bedrock" | "bedrock" => "AWS_ACCESS_KEY_ID".to_owned(),
        other => format!("{}_API_KEY", other.replace('-', "_").to_ascii_uppercase()),
    }
}

/// 判断给定端点是否属于主流直连提供商的官方端点（用于防止官方密钥外泄到第三方 `--base-url`）。
pub fn provider_endpoint_matches_official(provider_id: &str, endpoint: Option<&str>) -> bool {
    let normalized = endpoint.map(|url| url.trim_end_matches('/'));
    match normalize_provider_id(provider_id).as_str() {
        "openai" => matches!(normalized, None | Some("https://api.openai.com/v1")),
        "anthropic" => matches!(normalized, None | Some("https://api.anthropic.com")),
        "google" | "gemini" => matches!(
            normalized,
            None | Some("https://generativelanguage.googleapis.com")
        ),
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
    fn credential_update_debug_omits_secrets_and_endpoints() {
        let update = ProviderAuthUpdate {
            provider_id: "openai".into(),
            api_key: Some("secret-key".into()),
            base_url: Some("https://private.example".into()),
            protocol: None,
            default_model: None,
            is_custom: false,
        };
        let debug = format!("{update:?}");
        assert!(!debug.contains("secret-key") && !debug.contains("private.example"));
    }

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

    #[test]
    fn keychain_credential_metadata_guard_and_macos_stdin_quoting_work() {
        let mut store = AuthStore::new();
        store.insert(
            "openai",
            StoredCredential::Keychain {
                service: "medal-cli".to_owned(),
                account: "openai".to_owned(),
                base_url: Some("https://gw-a.example.com/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );
        let cred = store.get("openai").unwrap();
        assert!(cred.has_secret());
        assert_eq!(cred.display_mask(), "keychain:openai");
        // 修改 base_url 且未输入新密钥时，Keychain 凭据同样受防重绑定保护
        assert!(
            store
                .key_for_update("openai", None, Some("https://gw-b.example.com/v1"), false)
                .is_err()
        );

        let cmd = format_macos_security_add_cmd("medal-cli", "openai", "sk-\"secret\"\\1");
        assert_eq!(
            cmd,
            "add-generic-password -U -s \"medal-cli\" -a \"openai\" -w \"sk-\\\"secret\\\"\\\\1\"\n"
        );

        // 同端点更新协议时，Keychain 凭据应保持 Keychain 引用，不降级为明文 ApiKey。
        let updated = store
            .credential_for_update(
                "openai",
                None,
                Some("https://gw-a.example.com/v1/"),
                Some(WireProtocol::OpenAiResponses),
                false,
            )
            .unwrap();
        assert_eq!(
            updated,
            StoredCredential::Keychain {
                service: "medal-cli".to_owned(),
                account: "openai".to_owned(),
                base_url: Some("https://gw-a.example.com/v1/".to_owned()),
                protocol: Some(WireProtocol::OpenAiResponses),
            }
        );

        // 无密钥网关清空 base_url 时应拒绝保存空密钥。
        let mut keyless = AuthStore::new();
        keyless.insert(
            "localgw",
            StoredCredential::ApiKey {
                key: String::new(),
                base_url: Some("http://127.0.0.1:8080/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );
        assert!(
            keyless
                .credential_for_update("localgw", None, None, None, true)
                .is_err()
        );
    }

    #[test]
    fn validate_http_url_trims_and_rejects_non_http_schemes() {
        assert_eq!(validate_http_url(None).unwrap(), None);
        assert_eq!(validate_http_url(Some("   ")).unwrap(), None);
        assert_eq!(
            validate_http_url(Some("  https://api.example.com/v1  ")).unwrap(),
            Some("https://api.example.com/v1".to_owned())
        );
        assert_eq!(
            validate_http_url(Some("http://127.0.0.1:8080/v1")).unwrap(),
            Some("http://127.0.0.1:8080/v1".to_owned())
        );
        assert!(validate_http_url(Some("ftp://example.com")).is_err());
        assert!(validate_http_url(Some("api.example.com")).is_err());
    }
}
