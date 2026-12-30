//! 本地白名单过滤 HTTP / HTTPS `CONNECT` 代理（零 `unsafe`）。
//!
//! # 安全设计
//! - **按域名精确/后缀白名单放行**：支持放行 `crates.io`、`npmjs.org`、`pypi.org` 等受控包仓库，
//!   默认仅允许端口 `80` / `443`；
//! - **解析后 IP 强校验防 SSRF 与 DNS Rebinding**：在向远端发起 TCP 连接前先通过
//!   `tokio::net::lookup_host` 解析全部 IP，使用 `ipnet` 彻底阻断云元数据（`169.254.169.254` /
//!   `169.254.0.0/16`）、回环地址、RFC1918 内网、CGNAT、组播与 IPv6 ULA/链路本地段，
//!   并直接连向已验证的 `SocketAddr` 消除 TOCTOU 重绑定窗口。

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use ipnet::{Ipv4Net, Ipv6Net};
use medal_core::SandboxError;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// 常见开发构建包仓库的默认安全域名白名单建议集合。
pub const DEFAULT_DEV_ALLOWED_DOMAINS: &[&str] = &[
    "crates.io",
    "static.crates.io",
    "index.crates.io",
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
    "proxy.golang.org",
    "sum.golang.org",
    "github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
    "rubygems.org",
];

/// 本地白名单网络代理过滤策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainAllowlistPolicy {
    /// 允许访问的域名规则列表（支持精确匹配 `crates.io` 或后缀通配 `*.crates.io` / `.crates.io`）。
    pub allowed_domains: Vec<String>,
    /// 允许隧道连接的目标端口白名单（默认 `[80, 443]`）。
    pub allowed_ports: Vec<u16>,
    /// 是否强制阻断解析到内网、回环与云元数据（`169.254.169.254`）的 IP（默认 `true`）。
    pub block_private_ips: bool,
}

impl Default for DomainAllowlistPolicy {
    fn default() -> Self {
        Self {
            allowed_domains: Vec::new(),
            allowed_ports: vec![80, 443],
            block_private_ips: true,
        }
    }
}

impl DomainAllowlistPolicy {
    /// 使用内置常见开发包仓库（`crates.io`/`npmjs.org`/`pypi.org` 等）构建策略。
    pub fn dev_registries() -> Self {
        Self {
            allowed_domains: DEFAULT_DEV_ALLOWED_DOMAINS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            ..Self::default()
        }
    }

    /// 使用自定义域名列表构建策略（默认仅放行 80/443 并阻断内网/元数据 IP）。
    pub fn from_domains(domains: Vec<String>) -> Self {
        Self {
            allowed_domains: domains,
            ..Self::default()
        }
    }

    /// 校验目标 `(host, port)` 是否满足域名与端口白名单（拒绝裸 IP 字面量与非法主机名）。
    pub fn check_host_port(&self, host: &str, port: u16) -> Result<(), String> {
        if !self.allowed_ports.contains(&port) {
            return Err(format!("port {port} is not in proxy allowed_ports"));
        }
        let normalized =
            normalize_hostname(host).ok_or_else(|| format!("invalid target hostname '{host}'"))?;
        if normalized.parse::<IpAddr>().is_ok() {
            return Err(format!(
                "direct IP literal '{normalized}' is blocked by domain allowlist proxy"
            ));
        }
        if self
            .allowed_domains
            .iter()
            .any(|rule| domain_rule_matches(rule, &normalized))
        {
            Ok(())
        } else {
            Err(format!(
                "domain '{normalized}' is not in sandbox network allowlist"
            ))
        }
    }
}

/// 规范化主机名（去方括号、去末尾点、转小写、校验无空白或控制字符）。
pub fn normalize_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    let unwrapped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unwrapped.is_empty()
        || unwrapped.len() > 253
        || unwrapped
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '@')
    {
        return None;
    }
    Some(unwrapped.to_ascii_lowercase())
}

/// 判断规范化后的 `host` 是否匹配单条域名白名单规则（精确匹配或 `*.domain` / `.domain` 子域匹配）。
pub fn domain_rule_matches(rule: &str, normalized_host: &str) -> bool {
    let Some(clean_rule) = normalize_hostname(rule) else {
        return false;
    };
    if let Some(suffix) = clean_rule
        .strip_prefix("*.")
        .or_else(|| clean_rule.strip_prefix('.'))
    {
        if suffix.is_empty() {
            return false;
        }
        normalized_host == suffix
            || normalized_host
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
    } else {
        normalized_host == clean_rule
    }
}

/// 判断 IP 是否属于必须彻底阻断的云元数据（`169.254.169.254`）、内网、回环、链路本地或保留网段。
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped);
            }
            is_blocked_ipv6(v6)
        }
    }
}

fn is_blocked_ipv4(v4: Ipv4Addr) -> bool {
    const BLOCKED_V4: &[([u8; 4], u8)] = &[
        ([0, 0, 0, 0], 8),      // "this" network
        ([10, 0, 0, 0], 8),     // RFC1918 private
        ([100, 64, 0, 0], 10),  // CGNAT RFC6598
        ([127, 0, 0, 0], 8),    // Loopback
        ([169, 254, 0, 0], 16), // Link-local & cloud metadata (169.254.169.254)
        ([172, 16, 0, 0], 12),  // RFC1918 private
        ([192, 0, 0, 0], 24),   // IETF protocol assignments
        ([192, 168, 0, 0], 16), // RFC1918 private
        ([198, 18, 0, 0], 15),  // Benchmarking
        ([224, 0, 0, 0], 4),    // Multicast
        ([240, 0, 0, 0], 4),    // Reserved / broadcast
    ];
    BLOCKED_V4.iter().any(|&(octets, prefix)| {
        Ipv4Net::new(Ipv4Addr::from(octets), prefix).is_ok_and(|net| net.contains(&v4))
    })
}

fn is_blocked_ipv6(v6: Ipv6Addr) -> bool {
    const BLOCKED_V6: &[([u16; 8], u8)] = &[
        ([0xfc00, 0, 0, 0, 0, 0, 0, 0], 7),       // Unique Local (ULA)
        ([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10),      // Link-local
        ([0x0064, 0xff9b, 0, 0, 0, 0, 0, 0], 96), // NAT64
    ];
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return true;
    }
    BLOCKED_V6.iter().any(|&(segs, prefix)| {
        Ipv6Net::new(Ipv6Addr::from(segs), prefix).is_ok_and(|net| net.contains(&v6))
    })
}

/// 运行在 `127.0.0.1:<ephemeral>` 的本地白名单 HTTP/HTTPS `CONNECT` 代理句柄。
#[derive(Debug)]
pub struct LocalDomainProxy {
    addr: SocketAddr,
    cancel: CancellationToken,
}

impl Drop for LocalDomainProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl LocalDomainProxy {
    /// 启动本地白名单过滤代理并绑定到 `127.0.0.1` 随机空闲端口。
    pub async fn start(policy: DomainAllowlistPolicy) -> Result<Self, SandboxError> {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|err| {
            SandboxError::ExecutionFailed {
                message: format!("failed to bind local domain proxy: {err}"),
            }
        })?;
        let addr = listener
            .local_addr()
            .map_err(|err| SandboxError::ExecutionFailed {
                message: format!("failed to read local proxy address: {err}"),
            })?;
        let cancel = CancellationToken::new();
        let child_cancel = cancel.clone();
        let shared_policy = Arc::new(policy);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = child_cancel.cancelled() => break,
                    accept_res = listener.accept() => {
                        let Ok((stream, _)) = accept_res else {
                            break;
                        };
                        let p = Arc::clone(&shared_policy);
                        tokio::spawn(async move {
                            let _ = handle_proxy_client(stream, p).await;
                        });
                    }
                }
            }
        });

        Ok(Self { addr, cancel })
    }

    /// 返回监听地址。
    pub const fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// 返回可注入子进程环境变量的 `http://127.0.0.1:<port>` 代理地址。
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// 构造注入沙箱子进程的代理环境变量集合（同时兼容大写与小写工具约定）。
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        let url = self.proxy_url();
        let mut map = BTreeMap::new();
        map.insert("HTTP_PROXY".to_owned(), url.clone());
        map.insert("HTTPS_PROXY".to_owned(), url.clone());
        map.insert("http_proxy".to_owned(), url.clone());
        map.insert("https_proxy".to_owned(), url);
        map.insert("NO_PROXY".to_owned(), "localhost,127.0.0.1,::1".to_owned());
        map.insert("no_proxy".to_owned(), "localhost,127.0.0.1,::1".to_owned());
        map
    }

    /// 主动停止代理监听循环。
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

async fn handle_proxy_client(
    stream: TcpStream,
    policy: Arc<DomainAllowlistPolicy>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(());
    }

    let mut header_lines = Vec::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if header_lines.len() >= 128 {
            return send_error_response(reader.get_mut(), 431, "Too Many Headers").await;
        }
        header_lines.push(line);
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 3 {
        return send_error_response(reader.get_mut(), 400, "Malformed proxy request").await;
    }
    let method = parts[0];
    let target = parts[1];
    let version = parts[2];

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = parse_authority(target, 443) else {
            return send_error_response(reader.get_mut(), 400, "Invalid CONNECT authority").await;
        };
        let upstream_addr = match validate_and_resolve(&policy, &host, port).await {
            Ok(addr) => addr,
            Err(reason) => return send_error_response(reader.get_mut(), 403, &reason).await,
        };
        let mut upstream = match TcpStream::connect(upstream_addr).await {
            Ok(s) => s,
            Err(err) => {
                return send_error_response(
                    reader.get_mut(),
                    502,
                    &format!("Upstream connect failed: {err}"),
                )
                .await;
            }
        };
        let mut client = reader.into_inner();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        Ok(())
    } else {
        let Some((host, port, origin_path)) = parse_http_proxy_target(target) else {
            return send_error_response(reader.get_mut(), 400, "Invalid HTTP proxy target URL")
                .await;
        };
        let upstream_addr = match validate_and_resolve(&policy, &host, port).await {
            Ok(addr) => addr,
            Err(reason) => return send_error_response(reader.get_mut(), 403, &reason).await,
        };
        let mut upstream = match TcpStream::connect(upstream_addr).await {
            Ok(s) => s,
            Err(err) => {
                return send_error_response(
                    reader.get_mut(),
                    502,
                    &format!("Upstream connect failed: {err}"),
                )
                .await;
            }
        };

        let mut head = format!("{method} {origin_path} {version}\r\n");
        for line in header_lines {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:") || lower.starts_with("proxy-authorization:") {
                continue;
            }
            head.push_str(&line);
        }
        head.push_str("\r\n");
        upstream.write_all(head.as_bytes()).await?;
        let mut client = reader.into_inner();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        Ok(())
    }
}

async fn validate_and_resolve(
    policy: &DomainAllowlistPolicy,
    host: &str,
    port: u16,
) -> Result<SocketAddr, String> {
    policy.check_host_port(host, port)?;
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| format!("DNS resolution failed for '{host}': {err}"))?;
    let mut selected: Option<SocketAddr> = None;
    for addr in addrs {
        if policy.block_private_ips && is_blocked_ip(addr.ip()) {
            return Err(format!(
                "blocked resolved private/metadata IP {} for '{host}'",
                addr.ip()
            ));
        }
        if selected.is_none() {
            selected = Some(addr);
        }
    }
    selected.ok_or_else(|| format!("no IP addresses resolved for '{host}'"))
}

fn parse_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        return Some((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_owned(), p.parse::<u16>().ok()?)),
        None => Some((authority.to_owned(), default_port)),
    }
}

fn parse_http_proxy_target(target: &str) -> Option<(String, u16, String)> {
    let rest = target.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = parse_authority(authority, 80)?;
    Some((host, port, path.to_owned()))
}

async fn send_error_response(
    stream: &mut TcpStream,
    code: u16,
    message: &str,
) -> std::io::Result<()> {
    let reason = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
    stream.write_all(resp.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_allowlist_matches_exact_and_wildcards_and_rejects_raw_ips() {
        let policy = DomainAllowlistPolicy::from_domains(vec![
            "crates.io".to_owned(),
            "*.npmjs.org".to_owned(),
            ".pypi.org".to_owned(),
        ]);
        assert!(policy.check_host_port("crates.io", 443).is_ok());
        assert!(policy.check_host_port("CRATES.IO.", 443).is_ok());
        assert!(policy.check_host_port("registry.npmjs.org", 443).is_ok());
        assert!(policy.check_host_port("pypi.org", 443).is_ok());
        assert!(policy.check_host_port("files.pypi.org", 443).is_ok());

        // 拒绝子串欺骗、非白名单端口与裸 IP
        assert!(policy.check_host_port("evilcrates.io", 443).is_err());
        assert!(
            policy
                .check_host_port("crates.io.attacker.com", 443)
                .is_err()
        );
        assert!(policy.check_host_port("crates.io", 22).is_err());
        assert!(policy.check_host_port("169.254.169.254", 80).is_err());
        assert!(policy.check_host_port("127.0.0.1", 443).is_err());
    }

    #[test]
    fn blocks_cloud_metadata_private_loopback_and_ipv6_mapped_addresses() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 1, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_blocked_ip("::ffff:169.254.169.254".parse().unwrap()));
        assert!(is_blocked_ip("fe80::1".parse().unwrap()));
        assert!(is_blocked_ip("fd12:3456::1".parse().unwrap()));

        // 公网 IP 放行
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(140, 82, 114, 4))));
        assert!(!is_blocked_ip("2606:4700:4700::1111".parse().unwrap()));
    }
}
