//! 工作区 `.medal.toml` 持久化信任存储（基于规范路径与 SHA-256 内容摘要校验）。
//!
//! # 安全不变量
//! - 信任记录存放于用户目录 `~/.medal/trusted_projects.json`（Unix 强制 `0600` 权限）；
//! - 键为规范化后的工作区根目录路径，值为 `.medal.toml` 原始字节的 FIPS 180-4 SHA-256 十六进制摘要；
//! - 任何对 `.medal.toml` 的改动（哪怕单字节）都会使摘要失配，自动吊销既有信任并回退为忽略项目配置；
//! - 损坏或不可读的信任存储文件严格 fail-closed（返回 `false`，绝不误信未审计项目配置）。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::catalog_cache::default_medal_home;
use crate::error::CliError;

/// 全局信任清单文件名（位于 `~/.medal/` 下）。
pub const TRUSTED_PROJECTS_FILENAME: &str = "trusted_projects.json";

const STORE_VERSION: u32 = 1;

/// 返回默认的 `~/.medal/trusted_projects.json` 路径。
pub fn default_trusted_projects_path(medal_home: &Path) -> PathBuf {
    medal_home.join(TRUSTED_PROJECTS_FILENAME)
}

/// 计算 `.medal.toml` 原始字节的 64 位小写十六进制 SHA-256 摘要（使用 `ring::digest::SHA256`）。
pub fn project_config_sha256(bytes: &[u8]) -> String {
    let hash = digest(&SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in hash.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 将工作区根目录规范化为稳定的持久化索引键。
pub fn canonical_workspace_key(workspace_root: &Path) -> String {
    let canon = std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_owned());
    canon.display().to_string()
}

/// 持久化项目信任存储结构（`~/.medal/trusted_projects.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrustedProjectsStore {
    /// 文件格式版本号（当前为 `1`）。
    pub version: u32,
    /// `canonical_workspace_path -> sha256_hex` 映射表。
    pub projects: BTreeMap<String, String>,
}

impl Default for TrustedProjectsStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            projects: BTreeMap::new(),
        }
    }
}

impl TrustedProjectsStore {
    /// 创建空的项目信任存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从指定路径读取项目信任存储；文件不存在时返回空存储。
    pub fn load(path: &Path) -> Result<Self, CliError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::new()),
            Err(err) => return Err(CliError::Io(err)),
        };
        serde_json::from_str(&raw).map_err(|err| {
            CliError::Parse(format!(
                "failed to parse trusted projects store '{}': {err}",
                path.display()
            ))
        })
    }

    /// 以原子临时文件方式写盘（Unix 强制 `0600` 权限）。
    pub fn save(&self, path: &Path) -> Result<(), CliError> {
        use std::io::Write as _;

        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let body = serde_json::to_string_pretty(self).map_err(|err| {
            CliError::Parse(format!("failed to serialize trusted projects store: {err}"))
        })?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = tmp.as_file().metadata()?.permissions();
            perms.set_mode(0o600);
            tmp.as_file().set_permissions(perms)?;
        }
        tmp.write_all(body.as_bytes())?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|err| CliError::Io(err.error))?;
        Ok(())
    }

    /// 检查给定工作区的配置文件字节是否与已记录的 SHA-256 摘要精确一致。
    pub fn is_trusted(&self, workspace_root: &Path, config_bytes: &[u8]) -> bool {
        let key = canonical_workspace_key(workspace_root);
        let Some(recorded) = self.projects.get(&key) else {
            return false;
        };
        let actual = project_config_sha256(config_bytes);
        recorded.eq_ignore_ascii_case(&actual)
    }

    /// 记录或更新给定工作区配置文件的信任 SHA-256 摘要并返回该摘要。
    pub fn record_trust(&mut self, workspace_root: &Path, config_bytes: &[u8]) -> String {
        let key = canonical_workspace_key(workspace_root);
        let digest_hex = project_config_sha256(config_bytes);
        self.projects.insert(key, digest_hex.clone());
        digest_hex
    }

    /// 吊销给定工作区的持久化信任记录。
    pub fn revoke_trust(&mut self, workspace_root: &Path) -> bool {
        let key = canonical_workspace_key(workspace_root);
        self.projects.remove(&key).is_some()
    }
}

/// 检查指定工作区与 `.medal.toml` 内容是否已在默认 `~/.medal/trusted_projects.json` 中被信任。
pub fn is_project_config_trusted(workspace_root: &Path, config_bytes: &[u8]) -> bool {
    let medal_home = default_medal_home();
    if !medal_home.is_absolute() {
        return false;
    }
    let store_path = default_trusted_projects_path(&medal_home);
    is_project_config_trusted_at(&store_path, workspace_root, config_bytes)
}

/// 检查指定工作区与 `.medal.toml` 内容是否在给定信任存储文件中被信任（遇错 fail-closed 返回 `false`）。
pub fn is_project_config_trusted_at(
    store_path: &Path,
    workspace_root: &Path,
    config_bytes: &[u8],
) -> bool {
    if !store_path.is_file() {
        return false;
    }
    match TrustedProjectsStore::load(store_path) {
        Ok(store) => store.is_trusted(workspace_root, config_bytes),
        Err(err) => {
            tracing::warn!(%err, path = %store_path.display(), "ignoring unreadable trusted projects store");
            false
        }
    }
}

/// 将指定工作区与 `.medal.toml` 摘要持久化写入默认 `~/.medal/trusted_projects.json`。
pub fn record_project_config_trust(
    workspace_root: &Path,
    config_bytes: &[u8],
) -> Result<String, CliError> {
    let medal_home = default_medal_home();
    if !medal_home.is_absolute() {
        return Err(CliError::Config(
            "cannot persist project trust without an absolute HOME directory".to_owned(),
        ));
    }
    let store_path = default_trusted_projects_path(&medal_home);
    record_project_config_trust_at(&store_path, workspace_root, config_bytes)
}

/// 将指定工作区与 `.medal.toml` 摘要持久化写入给定信任存储文件。
pub fn record_project_config_trust_at(
    store_path: &Path,
    workspace_root: &Path,
    config_bytes: &[u8],
) -> Result<String, CliError> {
    let mut store = match TrustedProjectsStore::load(store_path) {
        Ok(existing) => existing,
        Err(err) => {
            tracing::warn!(%err, path = %store_path.display(), "rebuilding corrupted trusted projects store");
            TrustedProjectsStore::new()
        }
    };
    let digest_hex = store.record_trust(workspace_root, config_bytes);
    store.save(store_path)?;
    Ok(digest_hex)
}

/// 从默认 `~/.medal/trusted_projects.json` 中移除指定工作区的信任记录。
pub fn revoke_project_config_trust(workspace_root: &Path) -> Result<bool, CliError> {
    let medal_home = default_medal_home();
    if !medal_home.is_absolute() {
        return Ok(false);
    }
    let store_path = default_trusted_projects_path(&medal_home);
    revoke_project_config_trust_at(&store_path, workspace_root)
}

/// 从给定信任存储文件中移除指定工作区的信任记录。
pub fn revoke_project_config_trust_at(
    store_path: &Path,
    workspace_root: &Path,
) -> Result<bool, CliError> {
    if !store_path.is_file() {
        return Ok(false);
    }
    let mut store = TrustedProjectsStore::load(store_path)?;
    let removed = store.revoke_trust(workspace_root);
    if removed {
        store.save(store_path)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn computes_expected_sha256_digests() {
        assert_eq!(
            project_config_sha256(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            project_config_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn project_trust_persists_and_invalidates_on_any_tamper() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join(TRUSTED_PROJECTS_FILENAME);
        let ws = dir.path().join("repo");
        std::fs::create_dir_all(&ws).unwrap();

        let original = b"model = \"claude-sonnet-5-6\"\nsandbox = true\n";
        assert!(!is_project_config_trusted_at(&store_path, &ws, original));

        let digest = record_project_config_trust_at(&store_path, &ws, original).unwrap();
        assert_eq!(digest, project_config_sha256(original));
        assert!(is_project_config_trusted_at(&store_path, &ws, original));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 任何内容改动（哪怕单字符）都必须立即失效
        let tampered = b"model = \"claude-sonnet-5-6\"\nsandbox = false\n";
        assert!(!is_project_config_trusted_at(&store_path, &ws, tampered));

        // 撤销后原内容也不再信任
        assert!(revoke_project_config_trust_at(&store_path, &ws).unwrap());
        assert!(!is_project_config_trusted_at(&store_path, &ws, original));
    }

    #[test]
    fn corrupted_trust_store_fails_closed() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join(TRUSTED_PROJECTS_FILENAME);
        let ws = dir.path().join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&store_path, "{not valid json").unwrap();

        assert!(!is_project_config_trusted_at(
            &store_path,
            &ws,
            b"model = 'x'\n"
        ));
    }
}
