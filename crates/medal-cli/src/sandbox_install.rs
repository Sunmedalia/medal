//! 托管静态 Linux `medal-bwrap` 沙箱二进制下载、SHA-256 校验与原子安装模块。

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use medal_sandbox::MANAGED_BWRAP_FILENAME;
use tempfile::NamedTempFile;

use crate::error::CliError;

/// 默认托管 Release 仓库（`<owner>/<repo>`）。
pub const DEFAULT_RELEASE_REPO: &str = "Sunmedalia/medal";

/// Linux `x86_64` 托管静态 Bubblewrap 目标三元组。
pub const LINUX_X64_BWRAP_TARGET: &str = "x86_64-unknown-linux-musl";

/// Linux `aarch64` (ARM64) 托管静态 Bubblewrap 目标三元组。
pub const LINUX_ARM64_BWRAP_TARGET: &str = "aarch64-unknown-linux-musl";

const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
const MAX_BWRAP_BINARY_BYTES: usize = 16 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// 执行托管 `medal-bwrap` 安装时的配置参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxInstallOptions {
    /// GitHub 仓库（格式 `<owner>/<repo>`，默认 `Sunmedalia/medal`）。
    pub repo: String,
    /// Release 标签（`"latest"` 或形如 `"v0.0.3"`）。
    pub version: String,
    /// 目标安装目录（必须是绝对路径，例如 `~/.medal/bin`）。
    pub install_dir: PathBuf,
    /// 为 `true` 时即使目标位置已存在可执行文件也重新下载覆盖。
    pub force: bool,
}

/// 托管 `medal-bwrap` 安装结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxInstallOutcome {
    /// 最终落盘的 `medal-bwrap` 绝对路径。
    pub installed_path: PathBuf,
    /// 解析后的 Release 标签（或已有安装时的 `"installed"`）。
    pub tag: String,
    /// 对应的 Release 资产文件名。
    pub asset_name: String,
    /// 校验通过的 64 位小写十六进制 SHA-256 摘要。
    pub sha256: String,
    /// 是否复用了已存在的可执行文件而跳过下载。
    pub reused_existing: bool,
}

/// 根据 Release 标签与 CPU 架构构造托管 `medal-bwrap` 资产文件名（支持 Linux `x86_64` 与 `aarch64`）。
pub fn bwrap_asset_name(tag: &str, arch: &str) -> Option<String> {
    match arch {
        "x86_64" | "amd64" => Some(format!("medal-bwrap-{tag}-{LINUX_X64_BWRAP_TARGET}")),
        "aarch64" | "arm64" => Some(format!("medal-bwrap-{tag}-{LINUX_ARM64_BWRAP_TARGET}")),
        _ => None,
    }
}

/// 规范化并校验 Release 标签输入（允许 `"latest"` 或安全单段 `v...` 标签）。
pub fn normalize_release_tag(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse(
            "release version tag cannot be empty".into(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("latest") {
        return Ok("latest".to_owned());
    }
    let normalized = if trimmed.starts_with('v') {
        trimmed.to_owned()
    } else {
        format!("v{trimmed}")
    };
    if normalized.contains('/')
        || normalized.contains('\\')
        || normalized.contains("..")
        || normalized.contains('?')
        || normalized.contains('#')
        || !normalized.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(CliError::Parse(format!(
            "invalid release version tag '{trimmed}'"
        )));
    }
    Ok(normalized)
}

/// 校验 GitHub `<owner>/<repo>` 仓库标识符格式合法性。
pub fn validate_repo_slug(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    let Some((owner, repo)) = trimmed.split_once('/') else {
        return Err(CliError::Parse(format!(
            "invalid repository '{trimmed}'; expected '<owner>/<repo>'"
        )));
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.contains('/')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(repo) {
        return Err(CliError::Parse(format!(
            "invalid repository '{trimmed}'; expected '<owner>/<repo>'"
        )));
    }
    Ok(format!("{owner}/{repo}"))
}

/// 从 `SHA256SUMS.txt` 文本中解析目标资产对应的 64 位小写 SHA-256 摘要。
pub fn parse_sha256_entry(checksum_text: &str, asset_name: &str) -> Option<String> {
    for raw_line in checksum_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file_token) = parts.next() else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        let cleaned_name = file_token.strip_prefix('*').unwrap_or(file_token);
        if cleaned_name == asset_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// 纯 Rust FIPS 180-4 SHA-256 摘要计算（返回 64 位小写十六进制字符串）。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() + 8) % 64 != 0 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _) = padded.as_chunks::<64>();
    for chunk in blocks {
        let mut schedule = [0_u32; 64];
        let (words, _) = chunk.as_chunks::<4>();
        for (idx, word_bytes) in words.iter().enumerate() {
            schedule[idx] = u32::from_be_bytes(*word_bytes);
        }
        for i in 16..64 {
            let sigma0 = schedule[i - 15].rotate_right(7)
                ^ schedule[i - 15].rotate_right(18)
                ^ (schedule[i - 15] >> 3);
            let sigma1 = schedule[i - 2].rotate_right(17)
                ^ schedule[i - 2].rotate_right(19)
                ^ (schedule[i - 2] >> 10);
            schedule[i] = schedule[i - 16]
                .wrapping_add(sigma0)
                .wrapping_add(schedule[i - 7])
                .wrapping_add(sigma1);
        }

        let [
            mut r0,
            mut r1,
            mut r2,
            mut r3,
            mut r4,
            mut r5,
            mut r6,
            mut r7,
        ] = state;
        for i in 0..64 {
            let sum1 = r4.rotate_right(6) ^ r4.rotate_right(11) ^ r4.rotate_right(25);
            let ch = (r4 & r5) ^ ((!r4) & r6);
            let temp1 = r7
                .wrapping_add(sum1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(schedule[i]);
            let sum0 = r0.rotate_right(2) ^ r0.rotate_right(13) ^ r0.rotate_right(22);
            let maj = (r0 & r1) ^ (r0 & r2) ^ (r1 & r2);
            let temp2 = sum0.wrapping_add(maj);

            r7 = r6;
            r6 = r5;
            r5 = r4;
            r4 = r3.wrapping_add(temp1);
            r3 = r2;
            r2 = r1;
            r1 = r0;
            r0 = temp1.wrapping_add(temp2);
        }

        let next = [r0, r1, r2, r3, r4, r5, r6, r7];
        for (slot, delta) in state.iter_mut().zip(next) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = String::with_capacity(64);
    for word in state {
        let _ = write!(out, "{word:08x}");
    }
    out
}

/// 从 GitHub Releases 下载、校验 SHA-256 并原子安装托管静态 Linux `medal-bwrap`。
pub async fn install_hosted_bwrap(
    opts: &SandboxInstallOptions,
) -> Result<SandboxInstallOutcome, CliError> {
    if std::env::consts::OS != "linux" {
        return Err(CliError::Config(format!(
            "hosted medal-bwrap is only needed on Linux (current OS: {}; macOS uses built-in /usr/bin/sandbox-exec)",
            std::env::consts::OS
        )));
    }
    if bwrap_asset_name("probe", std::env::consts::ARCH).is_none() {
        return Err(CliError::Config(format!(
            "no prebuilt medal-bwrap binary is available for Linux/{}; install system bubblewrap or build via scripts/build-bwrap.sh",
            std::env::consts::ARCH
        )));
    }
    if !opts.install_dir.is_absolute() {
        return Err(CliError::Config(format!(
            "sandbox install directory '{}' must be an absolute path",
            opts.install_dir.display()
        )));
    }

    let repo = validate_repo_slug(&opts.repo)?;
    let requested_version = normalize_release_tag(&opts.version)?;
    let dest = opts.install_dir.join(MANAGED_BWRAP_FILENAME);
    if !opts.force
        && is_executable_file(&dest)
        && let Ok(existing_bytes) = std::fs::read(&dest)
        && existing_bytes.len() <= MAX_BWRAP_BINARY_BYTES
    {
        let asset_name = bwrap_asset_name(&requested_version, std::env::consts::ARCH)
            .unwrap_or_else(|| MANAGED_BWRAP_FILENAME.to_owned());
        return Ok(SandboxInstallOutcome {
            installed_path: dest,
            tag: requested_version,
            asset_name,
            sha256: sha256_hex(&existing_bytes),
            reused_existing: true,
        });
    }

    let client = build_release_http_client()?;

    let tag = if requested_version == "latest" {
        let latest_url = format!("https://github.com/{repo}/releases/latest");
        resolve_latest_release_tag(&client, &latest_url).await?
    } else {
        requested_version
    };

    let asset_name = bwrap_asset_name(&tag, std::env::consts::ARCH).ok_or_else(|| {
        CliError::Config(format!(
            "no prebuilt medal-bwrap asset for architecture '{}'",
            std::env::consts::ARCH
        ))
    })?;
    let base_url = format!("https://github.com/{repo}/releases/download/{tag}");
    download_and_install_bwrap_from_base_url(
        &client,
        &base_url,
        &tag,
        &asset_name,
        &opts.install_dir,
        opts.force,
    )
    .await
}

pub(crate) fn build_release_http_client() -> Result<reqwest::Client, CliError> {
    reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .user_agent(concat!("medal/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| CliError::Config(format!("failed to initialize HTTP client: {err}")))
}

pub(crate) async fn resolve_latest_release_tag(
    client: &reqwest::Client,
    latest_url: &str,
) -> Result<String, CliError> {
    let resp = client
        .get(latest_url)
        .send()
        .await
        .map_err(|err| CliError::Config(format!("failed to resolve {latest_url}: {err}")))?
        .error_for_status()
        .map_err(|err| CliError::Config(format!("failed to resolve {latest_url}: {err}")))?;

    let resolved_segment = resp
        .url()
        .path_segments()
        .and_then(|mut segs| segs.next_back())
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && *seg != "latest" && *seg != "releases")
        .ok_or_else(|| {
            CliError::Config(format!(
                "could not resolve latest release tag from {}",
                resp.url()
            ))
        })?;
    normalize_release_tag(resolved_segment)
}

pub(crate) async fn download_verified_release_asset(
    client: &reqwest::Client,
    base_url: &str,
    tag: &str,
    asset_name: &str,
    max_bytes: usize,
    missing_hint: &str,
) -> Result<(Vec<u8>, String), CliError> {
    let base = base_url.trim_end_matches('/');
    let checksum_url = format!("{base}/SHA256SUMS.txt");
    let checksum_bytes = download_bounded_bytes(client, &checksum_url, MAX_CHECKSUM_BYTES).await?;
    let checksum_text = String::from_utf8(checksum_bytes)
        .map_err(|err| CliError::Parse(format!("SHA256SUMS.txt is not valid UTF-8: {err}")))?;

    let expected_sha256 = parse_sha256_entry(&checksum_text, asset_name).ok_or_else(|| {
        CliError::Config(format!(
            "release '{tag}' does not include prebuilt '{asset_name}' in SHA256SUMS.txt; {missing_hint}"
        ))
    })?;

    let bin_url = format!("{base}/{asset_name}");
    let bin_bytes = download_bounded_bytes(client, &bin_url, max_bytes).await?;
    let actual_sha256 = sha256_hex(&bin_bytes);
    if actual_sha256 != expected_sha256 {
        return Err(CliError::Config(format!(
            "SHA-256 mismatch for '{asset_name}': expected {expected_sha256}, got {actual_sha256}"
        )));
    }
    Ok((bin_bytes, actual_sha256))
}

async fn download_and_install_bwrap_from_base_url(
    client: &reqwest::Client,
    base_url: &str,
    tag: &str,
    asset_name: &str,
    install_dir: &Path,
    force: bool,
) -> Result<SandboxInstallOutcome, CliError> {
    if !install_dir.is_absolute() {
        return Err(CliError::Config(format!(
            "sandbox install directory '{}' must be an absolute path",
            install_dir.display()
        )));
    }

    let dest = install_dir.join(MANAGED_BWRAP_FILENAME);
    if !force
        && is_executable_file(&dest)
        && let Ok(existing_bytes) = std::fs::read(&dest)
        && existing_bytes.len() <= MAX_BWRAP_BINARY_BYTES
    {
        return Ok(SandboxInstallOutcome {
            installed_path: dest,
            tag: tag.to_owned(),
            asset_name: asset_name.to_owned(),
            sha256: sha256_hex(&existing_bytes),
            reused_existing: true,
        });
    }

    let (bin_bytes, actual_sha256) = download_verified_release_asset(
        client,
        base_url,
        tag,
        asset_name,
        MAX_BWRAP_BINARY_BYTES,
        "try a newer --version, install system bubblewrap (bwrap), or build from source via scripts/build-bwrap.sh",
    )
    .await?;

    std::fs::create_dir_all(install_dir)?;
    let mut tmp = NamedTempFile::new_in(install_dir)?;
    tmp.write_all(&bin_bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = tmp.as_file().metadata()?.permissions();
        perms.set_mode(0o755);
        tmp.as_file().set_permissions(perms)?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(&dest).map_err(|err| CliError::Io(err.error))?;

    Ok(SandboxInstallOutcome {
        installed_path: dest,
        tag: tag.to_owned(),
        asset_name: asset_name.to_owned(),
        sha256: actual_sha256,
        reused_existing: false,
    })
}

pub(crate) async fn download_bounded_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, CliError> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|err| CliError::Config(format!("failed to download '{url}': {err}")))?
        .error_for_status()
        .map_err(|err| CliError::Config(format!("failed to download '{url}': {err}")))?;

    if let Some(len) = resp.content_length()
        && len > u64::try_from(max_bytes).unwrap_or(u64::MAX)
    {
        return Err(CliError::Config(format!(
            "download '{url}' exceeds maximum allowed size ({len} > {max_bytes} bytes)"
        )));
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| CliError::Config(format!("failed reading '{url}': {err}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CliError::Config(format!(
                "download '{url}' exceeds maximum allowed size ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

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
    fn computes_fips_sha256_vectors_and_parses_manifests() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let manifest = "\
1111111111111111111111111111111111111111111111111111111111111111  medal-v0.0.3-x86_64-unknown-linux-gnu\n\
ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789 *medal-bwrap-v0.0.3-x86_64-unknown-linux-musl\n";
        assert_eq!(
            parse_sha256_entry(manifest, "medal-bwrap-v0.0.3-x86_64-unknown-linux-musl"),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_owned())
        );
        assert_eq!(parse_sha256_entry(manifest, "missing-asset"), None);

        assert_eq!(
            validate_repo_slug("Sunmedalia/medal").unwrap(),
            "Sunmedalia/medal"
        );
        assert!(validate_repo_slug("bad").is_err());
        assert!(validate_repo_slug("../evil/repo").is_err());
        assert!(validate_repo_slug("owner/repo/extra").is_err());

        assert_eq!(normalize_release_tag("latest").unwrap(), "latest");
        assert_eq!(normalize_release_tag("0.0.3").unwrap(), "v0.0.3");
        assert_eq!(normalize_release_tag("v0.0.3").unwrap(), "v0.0.3");
        assert!(normalize_release_tag("../v0.0.3").is_err());
        assert!(normalize_release_tag("v0.0.3/bad").is_err());

        assert_eq!(
            bwrap_asset_name("v0.0.4", "x86_64").as_deref(),
            Some("medal-bwrap-v0.0.4-x86_64-unknown-linux-musl")
        );
        assert_eq!(
            bwrap_asset_name("v0.0.4", "aarch64").as_deref(),
            Some("medal-bwrap-v0.0.4-aarch64-unknown-linux-musl")
        );
        assert_eq!(
            bwrap_asset_name("v0.0.4", "arm64").as_deref(),
            Some("medal-bwrap-v0.0.4-aarch64-unknown-linux-musl")
        );
        assert_eq!(bwrap_asset_name("v0.0.4", "riscv64"), None);
    }

    #[tokio::test]
    async fn downloads_verifies_persists_with_0755_and_reuses_existing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let install_dir = dir.path().join("bin");
        let payload = b"#!/bin/sh\necho bubblewrap 0.11.0\n".to_vec();
        let digest = sha256_hex(&payload);
        let asset = "medal-bwrap-v0.0.3-x86_64-unknown-linux-musl";
        let manifest = format!("{digest}  {asset}\n").into_bytes();

        let mut routes = HashMap::new();
        routes.insert("/SHA256SUMS.txt".to_owned(), (200, manifest));
        routes.insert(format!("/{asset}"), (200, payload.clone()));
        let base_url = spawn_mock_http(routes).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let outcome = download_and_install_bwrap_from_base_url(
            &client,
            &base_url,
            "v0.0.3",
            asset,
            &install_dir,
            false,
        )
        .await
        .unwrap();
        assert!(!outcome.reused_existing);
        assert_eq!(outcome.sha256, digest);
        assert_eq!(std::fs::read(&outcome.installed_path).unwrap(), payload);
        let mode = std::fs::metadata(&outcome.installed_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);

        let reused = download_and_install_bwrap_from_base_url(
            &client,
            &base_url,
            "v0.0.3",
            asset,
            &install_dir,
            false,
        )
        .await
        .unwrap();
        assert!(reused.reused_existing);
        assert_eq!(reused.sha256, digest);
    }

    #[tokio::test]
    async fn rejects_checksum_mismatch_and_missing_manifest_entry_without_writing() {
        let dir = tempdir().unwrap();
        let install_dir = dir.path().join("bin");
        let asset = "medal-bwrap-v0.0.3-x86_64-unknown-linux-musl";

        let mut bad_hash_routes = HashMap::new();
        bad_hash_routes.insert(
            "/SHA256SUMS.txt".to_owned(),
            (200, format!("{}  {asset}\n", "0".repeat(64)).into_bytes()),
        );
        bad_hash_routes.insert(format!("/{asset}"), (200, b"tampered".to_vec()));
        let bad_base = spawn_mock_http(bad_hash_routes).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let mismatch = download_and_install_bwrap_from_base_url(
            &client,
            &bad_base,
            "v0.0.3",
            asset,
            &install_dir,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            mismatch.to_string().contains("SHA-256 mismatch"),
            "unexpected error: {mismatch}"
        );
        assert!(!install_dir.join(MANAGED_BWRAP_FILENAME).exists());

        let mut missing_entry_routes = HashMap::new();
        missing_entry_routes.insert(
            "/SHA256SUMS.txt".to_owned(),
            (
                200,
                format!(
                    "{}  medal-v0.0.2-x86_64-unknown-linux-gnu\n",
                    "1".repeat(64)
                )
                .into_bytes(),
            ),
        );
        let missing_base = spawn_mock_http(missing_entry_routes).await;
        let missing = download_and_install_bwrap_from_base_url(
            &client,
            &missing_base,
            "v0.0.2",
            asset,
            &install_dir,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            missing.to_string().contains("does not include prebuilt"),
            "unexpected error: {missing}"
        );
        assert!(!install_dir.join(MANAGED_BWRAP_FILENAME).exists());
    }
}
