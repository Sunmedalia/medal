//! `medal update` 自升级与版本检查模块：复用 GitHub Releases 下载与 `SHA256SUMS.txt` 验签逻辑。

use std::cmp::Ordering;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::error::CliError;
use crate::sandbox_install::{
    DEFAULT_RELEASE_REPO, build_release_http_client, download_verified_release_asset,
    normalize_release_tag, resolve_latest_release_tag, validate_repo_slug,
};

/// Linux `x86_64` 预编译二进制目标三元组。
pub const LINUX_X64_MEDAL_TARGET: &str = "x86_64-unknown-linux-gnu";

/// Linux `aarch64` (ARM64) 预编译二进制目标三元组。
pub const LINUX_ARM64_MEDAL_TARGET: &str = "aarch64-unknown-linux-gnu";

/// macOS Apple Silicon (`aarch64`) 预编译二进制目标三元组。
pub const MACOS_ARM64_MEDAL_TARGET: &str = "aarch64-apple-darwin";

const MAX_MEDAL_BINARY_BYTES: usize = 128 * 1024 * 1024;

/// `medal update` 执行参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfUpdateOptions {
    /// GitHub 仓库（格式 `<owner>/<repo>`，默认 `Sunmedalia/medal`）。
    pub repo: String,
    /// 目标 Release 标签（`"latest"` 或形如 `"v0.0.4"`）。
    pub version: String,
    /// 为 `true` 时仅查询最新版本并比对，不下载或替换二进制。
    pub check_only: bool,
    /// 可选覆盖目标二进制路径（省略时默认更新 `std::env::current_exe()`）。
    pub target_path: Option<PathBuf>,
}

impl Default for SelfUpdateOptions {
    fn default() -> Self {
        Self {
            repo: DEFAULT_RELEASE_REPO.to_owned(),
            version: "latest".to_owned(),
            check_only: false,
            target_path: None,
        }
    }
}

/// `medal update` 执行结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfUpdateOutcome {
    /// 当前版本已与目标版本一致（或高于最新版本）。
    UpToDate {
        /// 当前二进制版本（不带 `v` 前缀，如 `0.0.3`）。
        current_version: String,
        /// 目标 Release 标签（如 `v0.0.3`）。
        latest_tag: String,
    },
    /// `--check` 模式下检测到新版本或可切换的目标版本。
    UpdateAvailable {
        /// 当前二进制版本。
        current_version: String,
        /// 目标 Release 标签。
        latest_tag: String,
        /// 对应平台的预编译资产文件名。
        asset_name: String,
    },
    /// 已下载、通过 SHA-256 校验并原子替换目标二进制。
    Updated {
        /// 升级前版本。
        previous_version: String,
        /// 升级后的 Release 标签。
        new_tag: String,
        /// 对应的 Release 资产文件名。
        asset_name: String,
        /// 替换后的二进制绝对路径。
        installed_path: PathBuf,
        /// 校验通过的 64 位小写 SHA-256 摘要。
        sha256: String,
    },
}

/// 根据宿主 OS 与 CPU 架构解析对应的 `release.yml` 预编译目标三元组。
pub fn medal_target_triple(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64" | "amd64") => Some(LINUX_X64_MEDAL_TARGET),
        ("linux", "aarch64" | "arm64") => Some(LINUX_ARM64_MEDAL_TARGET),
        ("macos", "aarch64" | "arm64") => Some(MACOS_ARM64_MEDAL_TARGET),
        _ => None,
    }
}

/// 根据 Release 标签、OS 与 CPU 架构构造预编译 `medal` 资产文件名。
pub fn medal_asset_name(tag: &str, os: &str, arch: &str) -> Option<String> {
    medal_target_triple(os, arch).map(|target| format!("medal-{tag}-{target}"))
}

struct SemverParts<'a> {
    core: (u64, u64, u64),
    pre: Option<&'a str>,
}

fn split_semver_parts(raw: &str) -> Option<SemverParts<'_>> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let without_build = stripped.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p)),
        Some((_, _)) => return None,
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemverParts {
        core: (major, minor, patch),
        pre,
    })
}

fn compare_prerelease(lhs: Option<&str>, rhs: Option<&str>) -> Ordering {
    match (lhs, rhs) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(a), Some(b)) => {
            let mut a_iter = a.split('.');
            let mut b_iter = b.split('.');
            loop {
                match (a_iter.next(), b_iter.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(x), Some(y)) => {
                        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                            (Ok(xn), Ok(yn)) => xn.cmp(&yn),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => x.cmp(y),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

fn compare_semver(lhs: &str, rhs: &str) -> Option<Ordering> {
    let l = split_semver_parts(lhs)?;
    let r = split_semver_parts(rhs)?;
    Some(
        l.core
            .cmp(&r.core)
            .then_with(|| compare_prerelease(l.pre, r.pre)),
    )
}

/// 解析形如 `v0.0.4` 或 `0.0.4-rc.1` 的核心 `SemVer` 三元组 `(major, minor, patch)`。
pub fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    split_semver_parts(raw).map(|parts| parts.core)
}

/// 判断当前运行版本是否已经满足目标 Release 标签（当请求 `"latest"` 时，按 `SemVer 2.0.0` 比较，高于或等于均视为已最新）。
pub fn is_up_to_date(current_version: &str, target_tag: &str, requesting_latest: bool) -> bool {
    let cur = current_version
        .trim()
        .strip_prefix('v')
        .unwrap_or(current_version.trim());
    let tgt = target_tag
        .trim()
        .strip_prefix('v')
        .unwrap_or(target_tag.trim());
    if cur == tgt {
        return true;
    }
    if requesting_latest && let Some(ord) = compare_semver(cur, tgt) {
        return matches!(ord, Ordering::Greater | Ordering::Equal);
    }
    false
}

/// 轻量查询 GitHub Release 最新版本标签。
pub async fn check_latest_release_tag(repo: &str) -> Result<String, CliError> {
    let valid_repo = validate_repo_slug(repo)?;
    let client = build_release_http_client()?;
    let latest_url = format!("https://github.com/{valid_repo}/releases/latest");
    resolve_latest_release_tag(&client, &latest_url).await
}

/// 执行 `medal update`：支持 `--check` 轻量检查，或在 SHA-256 校验通过后原子替换当前二进制。
pub async fn run_self_update(opts: &SelfUpdateOptions) -> Result<SelfUpdateOutcome, CliError> {
    let repo = validate_repo_slug(&opts.repo)?;
    let requested = normalize_release_tag(&opts.version)?;
    let requesting_latest = requested == "latest";
    let current_version = env!("CARGO_PKG_VERSION").to_owned();

    let client = build_release_http_client()?;
    let tag = if requesting_latest {
        let latest_url = format!("https://github.com/{repo}/releases/latest");
        resolve_latest_release_tag(&client, &latest_url).await?
    } else {
        requested
    };

    let asset_name = medal_asset_name(&tag, std::env::consts::OS, std::env::consts::ARCH)
        .ok_or_else(|| {
            CliError::Config(format!(
                "no prebuilt medal release binary is available for {}/{} (supported: Linux x86_64/aarch64, macOS aarch64)",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        })?;

    if is_up_to_date(&current_version, &tag, requesting_latest) {
        return Ok(SelfUpdateOutcome::UpToDate {
            current_version,
            latest_tag: tag,
        });
    }

    if opts.check_only {
        return Ok(SelfUpdateOutcome::UpdateAvailable {
            current_version,
            latest_tag: tag,
            asset_name,
        });
    }

    let dest = if let Some(path) = &opts.target_path {
        path.clone()
    } else {
        let exe = std::env::current_exe().map_err(|err| {
            CliError::Config(format!("failed to locate current medal executable: {err}"))
        })?;
        std::fs::canonicalize(&exe).unwrap_or(exe)
    };

    let base_url = format!("https://github.com/{repo}/releases/download/{tag}");
    download_and_replace_binary_from_base_url(
        &client,
        &base_url,
        &current_version,
        &tag,
        &asset_name,
        &dest,
    )
    .await
}

async fn download_and_replace_binary_from_base_url(
    client: &reqwest::Client,
    base_url: &str,
    current_version: &str,
    tag: &str,
    asset_name: &str,
    dest: &Path,
) -> Result<SelfUpdateOutcome, CliError> {
    if !dest.is_absolute() {
        return Err(CliError::Config(format!(
            "update target path '{}' must be an absolute path",
            dest.display()
        )));
    }
    let parent = dest.parent().ok_or_else(|| {
        CliError::Config(format!(
            "update target path '{}' has no parent directory",
            dest.display()
        ))
    })?;

    let (bin_bytes, actual_sha256) = download_verified_release_asset(
        client,
        base_url,
        tag,
        asset_name,
        MAX_MEDAL_BINARY_BYTES,
        "check available release assets or pass --version <tag>",
    )
    .await?;

    std::fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(&bin_bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = tmp.as_file().metadata()?.permissions();
        perms.set_mode(0o755);
        tmp.as_file().set_permissions(perms)?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|err| CliError::Io(err.error))?;

    Ok(SelfUpdateOutcome::Updated {
        previous_version: current_version.to_owned(),
        new_tag: tag.to_owned(),
        asset_name: asset_name.to_owned(),
        installed_path: dest.to_path_buf(),
        sha256: actual_sha256,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::sandbox_install::sha256_hex;

    async fn spawn_mock_http(routes: HashMap<String, (u16, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = routes
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| (404, b"not found".to_vec()));
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn resolves_release_asset_names_for_supported_targets_and_semver() {
        assert_eq!(
            medal_asset_name("v0.0.4", "linux", "x86_64").as_deref(),
            Some("medal-v0.0.4-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            medal_asset_name("v0.0.4", "linux", "aarch64").as_deref(),
            Some("medal-v0.0.4-aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            medal_asset_name("v0.0.4", "macos", "aarch64").as_deref(),
            Some("medal-v0.0.4-aarch64-apple-darwin")
        );
        assert_eq!(medal_asset_name("v0.0.4", "macos", "x86_64"), None);
        assert_eq!(medal_asset_name("v0.0.4", "windows", "x86_64"), None);

        assert_eq!(parse_semver_tuple("0.0.3"), Some((0, 0, 3)));
        assert_eq!(parse_semver_tuple("v1.2.3-rc.1"), Some((1, 2, 3)));
        assert_eq!(parse_semver_tuple("bad"), None);

        assert!(is_up_to_date("0.0.3", "v0.0.3", true));
        assert!(is_up_to_date("0.0.4", "v0.0.3", true));
        assert!(!is_up_to_date("0.0.3", "v0.0.4", true));
        // Explicit version downgrade/pin is allowed when not requesting latest
        assert!(!is_up_to_date("0.0.4", "v0.0.3", false));

        // SemVer 2.0.0 prerelease precedence: prerelease < stable release
        assert!(!is_up_to_date("0.0.4-rc.1", "v0.0.4", true));
        assert!(is_up_to_date("0.0.4", "v0.0.4-rc.1", true));
        assert!(!is_up_to_date("0.0.4-rc.1", "v0.0.4-rc.2", true));
        assert!(is_up_to_date("0.0.4-rc.10", "v0.0.4-rc.2", true));
        assert!(!is_up_to_date("0.0.4-alpha", "v0.0.4-alpha.1", true));
    }

    #[tokio::test]
    async fn verifies_sha256_before_atomically_replacing_binary() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("medal");
        std::fs::write(&target, b"old-medal-binary").unwrap();

        let new_payload = b"#!/bin/sh\necho medal 0.0.4\n".to_vec();
        let digest = sha256_hex(&new_payload);
        let asset = "medal-v0.0.4-aarch64-apple-darwin";
        let manifest = format!("{digest}  {asset}\n").into_bytes();

        let mut routes = HashMap::new();
        routes.insert("/SHA256SUMS.txt".to_owned(), (200, manifest));
        routes.insert(format!("/{asset}"), (200, new_payload.clone()));
        let base_url = spawn_mock_http(routes).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let outcome = download_and_replace_binary_from_base_url(
            &client, &base_url, "0.0.3", "v0.0.4", asset, &target,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            SelfUpdateOutcome::Updated {
                previous_version: "0.0.3".to_owned(),
                new_tag: "v0.0.4".to_owned(),
                asset_name: asset.to_owned(),
                installed_path: target.clone(),
                sha256: digest,
            }
        );
        assert_eq!(std::fs::read(&target).unwrap(), new_payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[tokio::test]
    async fn rejects_tampered_update_without_touching_existing_binary() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("medal");
        std::fs::write(&target, b"original-good-binary").unwrap();

        let asset = "medal-v0.0.4-x86_64-unknown-linux-gnu";
        let mut routes = HashMap::new();
        routes.insert(
            "/SHA256SUMS.txt".to_owned(),
            (200, format!("{}  {asset}\n", "a".repeat(64)).into_bytes()),
        );
        routes.insert(format!("/{asset}"), (200, b"tampered-binary".to_vec()));
        let base_url = spawn_mock_http(routes).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let err = download_and_replace_binary_from_base_url(
            &client, &base_url, "0.0.3", "v0.0.4", asset, &target,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"));
        assert_eq!(std::fs::read(&target).unwrap(), b"original-good-binary");
    }
}
