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
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ipnet::{Ipv4Net, Ipv6Net};
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

/// 单条代理请求行或 HTTP 头行最大允许字节数（16 KiB，防止恶意长行 OOM）。
const MAX_PROXY_LINE_BYTES: usize = 16 * 1024;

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
        ([0x0000, 0, 0, 0, 0, 0, 0, 0], 96), // Deprecated IPv4-compatible (::/96)
        ([0x0064, 0xff9b, 0, 0, 0, 0, 0, 0], 96), // NAT64
        ([0x0100, 0, 0, 0, 0, 0, 0, 0], 64), // Discard-Only (RFC 6666)
        ([0x2001, 0x0000, 0, 0, 0, 0, 0, 0], 32), // Teredo tunneling
        ([0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32), // Documentation
        ([0x2002, 0, 0, 0, 0, 0, 0, 0], 16), // 6to4 (embeds IPv4)
        ([0xfc00, 0, 0, 0, 0, 0, 0, 0], 7),  // Unique Local (ULA)
        ([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10), // Link-local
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

/// 包装任意底层 [`ExecutionSandbox`]，按需惰性启动 [`LocalDomainProxy`] 并向无外网子进程注入受控代理环境变量。
///
/// 结合 macOS Seatbelt 的“阻断外网 + 仅放行 Loopback”能力，沙箱子进程无法直连外网或内网元数据 IP，
/// 只能经本机白名单代理访问 `allowed_domains` 中的域名。
pub struct DomainProxySandbox {
    inner: Arc<dyn ExecutionSandbox>,
    policy: DomainAllowlistPolicy,
    proxy: OnceCell<LocalDomainProxy>,
}

impl fmt::Debug for DomainProxySandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainProxySandbox")
            .field("policy", &self.policy)
            .field("proxy_started", &self.proxy.initialized())
            .finish_non_exhaustive()
    }
}

impl DomainProxySandbox {
    /// 用受控域名白名单代理包装指定底层沙箱。
    pub fn new(inner: Arc<dyn ExecutionSandbox>, policy: DomainAllowlistPolicy) -> Self {
        Self {
            inner,
            policy,
            proxy: OnceCell::new(),
        }
    }

    /// 返回当前生效的域名白名单策略。
    pub const fn policy(&self) -> &DomainAllowlistPolicy {
        &self.policy
    }

    async fn prepare_spec(&self, mut spec: CommandSpec) -> Result<CommandSpec, SandboxError> {
        if !spec.bypass_sandbox && !spec.allow_network && !self.policy.allowed_domains.is_empty() {
            let proxy = self
                .proxy
                .get_or_try_init(|| LocalDomainProxy::start(self.policy.clone()))
                .await?;
            spec.sandbox_overrides.local_proxy_port = Some(proxy.local_addr().port());
            for (k, v) in proxy.env_vars() {
                spec.env.insert(k, v);
            }
        }
        Ok(spec)
    }
}

#[async_trait]
impl ExecutionSandbox for DomainProxySandbox {
    fn review_permissions(&self) -> serde_json::Value {
        let mut permissions = self.inner.review_permissions();
        permissions["allowed_domains"] = serde_json::json!(self.policy.allowed_domains);
        permissions
    }

    fn is_os_sandboxed(&self) -> bool {
        self.inner.is_os_sandboxed()
    }

    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        self.inner.validate_path(path, access)
    }

    fn open_file_read(&self, path: &Path) -> Result<(PathBuf, std::fs::File), SandboxError> {
        self.inner.open_file_read(path)
    }

    fn write_file_atomic(&self, path: &Path, data: &[u8]) -> Result<PathBuf, SandboxError> {
        self.inner.write_file_atomic(path, data)
    }

    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let spec = self.prepare_spec(spec).await?;
        self.inner.exec(spec, cancel).await
    }

    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let spec = self.prepare_spec(spec).await?;
        self.inner.exec_streaming(spec, cancel, on_chunk).await
    }

    async fn exec_with_io(
        &self,
        spec: CommandSpec,
        io: ProcessIoOptions,
        cancel: CancellationToken,
        on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        let spec = self.prepare_spec(spec).await?;
        self.inner.exec_with_io(spec, io, cancel, on_chunk).await
    }
}

enum LineReadOutcome {
    Eof,
    Line(String),
    TooLong,
}

async fn read_line_limited(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
) -> std::io::Result<LineReadOutcome> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return if out.is_empty() {
                Ok(LineReadOutcome::Eof)
            } else {
                Ok(LineReadOutcome::Line(
                    String::from_utf8_lossy(&out).into_owned(),
                ))
            };
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Ok(LineReadOutcome::TooLong);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(LineReadOutcome::Line(
                String::from_utf8_lossy(&out).into_owned(),
            ));
        }
        if out.len().saturating_add(buf.len()) > max_bytes {
            let n = buf.len();
            reader.consume(n);
            return Ok(LineReadOutcome::TooLong);
        }
        out.extend_from_slice(buf);
        let n = buf.len();
        reader.consume(n);
    }
}

async fn handle_proxy_client(
    stream: TcpStream,
    policy: Arc<DomainAllowlistPolicy>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let request_line = match read_line_limited(&mut reader, MAX_PROXY_LINE_BYTES).await? {
        LineReadOutcome::Eof => return Ok(()),
        LineReadOutcome::TooLong => {
            return send_error_response(reader.get_mut(), 431, "Request line too long").await;
        }
        LineReadOutcome::Line(line) => line,
    };

    let mut header_lines = Vec::new();
    loop {
        let line = match read_line_limited(&mut reader, MAX_PROXY_LINE_BYTES).await? {
            LineReadOutcome::Eof => break,
            LineReadOutcome::TooLong => {
                return send_error_response(reader.get_mut(), 431, "Request header too long").await;
            }
            LineReadOutcome::Line(l) => l,
        };
        if line == "\r\n" || line == "\n" {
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
        handle_connect_tunnel(reader, target, &policy).await
    } else {
        handle_http_forward(reader, method, target, version, header_lines, &policy).await
    }
}

async fn handle_connect_tunnel(
    mut reader: BufReader<TcpStream>,
    target: &str,
    policy: &DomainAllowlistPolicy,
) -> std::io::Result<()> {
    let Some((host, port)) = parse_authority(target, 443) else {
        return send_error_response(reader.get_mut(), 400, "Invalid CONNECT authority").await;
    };
    let upstream_addrs = match validate_and_resolve(policy, &host, port).await {
        Ok(addrs) => addrs,
        Err(reason) => return send_error_response(reader.get_mut(), 403, &reason).await,
    };
    let mut upstream = match connect_validated_addrs(&upstream_addrs).await {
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
    let leftover = reader.buffer().to_vec();
    let mut client = reader.into_inner();
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn handle_http_forward(
    mut reader: BufReader<TcpStream>,
    method: &str,
    target: &str,
    version: &str,
    header_lines: Vec<String>,
    policy: &DomainAllowlistPolicy,
) -> std::io::Result<()> {
    let Some((host, port, origin_path)) = parse_http_proxy_target(target) else {
        return send_error_response(reader.get_mut(), 400, "Invalid HTTP proxy target URL").await;
    };
    // 防 Domain Fronting：若显式传入 Host 头，必须与已校验的目标域名一致
    let norm_target_host = normalize_hostname(&host).unwrap_or_default();
    for line in &header_lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            let header_host = parse_authority(v.trim(), port)
                .and_then(|(h, _)| normalize_hostname(&h))
                .unwrap_or_default();
            if header_host != norm_target_host {
                return send_error_response(
                    reader.get_mut(),
                    400,
                    "Host header does not match proxy target URL",
                )
                .await;
            }
        }
    }
    let upstream_addrs = match validate_and_resolve(policy, &host, port).await {
        Ok(addrs) => addrs,
        Err(reason) => return send_error_response(reader.get_mut(), 403, &reason).await,
    };
    let mut upstream = match connect_validated_addrs(&upstream_addrs).await {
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

    let host_header = if port == 80 {
        norm_target_host
    } else {
        format!("{norm_target_host}:{port}")
    };
    let mut head =
        format!("{method} {origin_path} {version}\r\nHost: {host_header}\r\nConnection: close\r\n");
    for line in header_lines {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("host:")
            || lower.starts_with("connection:")
            || lower.starts_with("keep-alive:")
            || lower.starts_with("proxy-connection:")
            || lower.starts_with("proxy-authorization:")
        {
            continue;
        }
        head.push_str(&line);
    }
    head.push_str("\r\n");
    // 关键修复：把 BufReader 预读缓冲中残留的请求体字节与转发请求头合并一次写出，防止 POST/PUT 正文丢失或拆包
    let leftover = reader.buffer();
    let mut initial = Vec::with_capacity(head.len() + leftover.len());
    initial.extend_from_slice(head.as_bytes());
    initial.extend_from_slice(leftover);
    upstream.write_all(&initial).await?;
    let mut client = reader.into_inner();
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn validate_and_resolve(
    policy: &DomainAllowlistPolicy,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, String> {
    policy.check_host_port(host, port)?;
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| format!("DNS resolution failed for '{host}': {err}"))?;
    let mut validated = Vec::new();
    for addr in addrs {
        if policy.block_private_ips && is_blocked_ip(addr.ip()) {
            return Err(format!(
                "blocked resolved private/metadata IP {} for '{host}'",
                addr.ip()
            ));
        }
        validated.push(addr);
    }
    if validated.is_empty() {
        Err(format!("no IP addresses resolved for '{host}'"))
    } else {
        Ok(validated)
    }
}

/// 依次尝试已通过 SSRF 校验的候选地址（支持双栈 IPv6/IPv4 容错回退，绝不重新解析 DNS）。
async fn connect_validated_addrs(addrs: &[SocketAddr]) -> std::io::Result<TcpStream> {
    let mut last_err = None;
    for &addr in addrs {
        match TcpStream::connect(addr).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no validated upstream address available",
        )
    }))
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
        assert!(is_blocked_ip("::127.0.0.1".parse().unwrap()));
        assert!(is_blocked_ip("2002:a9fe:a9fe::1".parse().unwrap()));

        // 公网 IP 放行
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(140, 82, 114, 4))));
        assert!(!is_blocked_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[tokio::test]
    async fn local_domain_proxy_enforces_allowlist_ssrf_host_match_and_preserves_post_body() {
        use tokio::io::AsyncReadExt;

        // 1. 端到端测试：拒绝非白名单域名、169.254.169.254、Host 伪造与超长请求行
        let strict_proxy = LocalDomainProxy::start(DomainAllowlistPolicy::from_domains(vec![
            "crates.io".to_owned(),
            "localhost".to_owned(),
        ]))
        .await
        .unwrap();
        let addr = strict_proxy.local_addr();

        let send_raw = |payload: Vec<u8>| async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(&payload).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        };

        let resp_blocked = send_raw(
            b"CONNECT evil.example.com:443 HTTP/1.1\r\nHost: evil.example.com:443\r\n\r\n".to_vec(),
        )
        .await;
        assert!(resp_blocked.starts_with("HTTP/1.1 403"), "{resp_blocked}");

        let resp_meta = send_raw(b"GET http://169.254.169.254/latest/meta-data/ HTTP/1.1\r\nHost: 169.254.169.254\r\n\r\n".to_vec()).await;
        assert!(resp_meta.starts_with("HTTP/1.1 403"), "{resp_meta}");

        // localhost 解析到 127.0.0.1，在 block_private_ips=true 时即便在域名白名单里也必须被解析后 SSRF 防线拦截
        let resp_ssrf = send_raw(
            b"GET http://localhost:80/secret HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
        )
        .await;
        assert!(resp_ssrf.starts_with("HTTP/1.1 403"), "{resp_ssrf}");

        // Domain fronting: URL 为 crates.io 但 Host 头伪造为 attacker.com
        let resp_front =
            send_raw(b"GET http://crates.io/api HTTP/1.1\r\nHost: attacker.com\r\n\r\n".to_vec())
                .await;
        assert!(resp_front.starts_with("HTTP/1.1 400"), "{resp_front}");

        // 超长请求行（> 16 KiB）必须返回 431 防止 OOM
        let mut huge = b"GET http://crates.io/".to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_PROXY_LINE_BYTES + 64));
        huge.extend_from_slice(b" HTTP/1.1\r\n\r\n");
        let resp_431 = send_raw(huge).await;
        assert!(resp_431.starts_with("HTTP/1.1 431"), "{resp_431}");
    }

    #[tokio::test]
    async fn local_domain_proxy_preserves_post_body_and_injects_sandbox_env() {
        use tokio::io::AsyncReadExt;

        // 1. 验证 HTTP POST 请求体在单包发送（被 BufReader 预读）时不会丢失
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            let (mut s, _) = upstream.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buf = [0u8; 4096];
            while !received.windows(18).any(|w| w == b"payload=hello-body") {
                let n = s.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            let req = String::from_utf8_lossy(&received).into_owned();
            assert!(req.contains("POST /submit HTTP/1.1"), "{req}");
            assert!(req.contains("payload=hello-body"), "POST body lost: {req}");
            let body = "accepted";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
        });

        let post_proxy = LocalDomainProxy::start(DomainAllowlistPolicy {
            allowed_domains: vec!["localhost".to_owned()],
            allowed_ports: vec![up_port],
            block_private_ips: false,
        })
        .await
        .unwrap();
        let mut s = TcpStream::connect(post_proxy.local_addr()).await.unwrap();
        let post_req = format!(
            "POST http://localhost:{up_port}/submit HTTP/1.1\r\nHost: localhost:{up_port}\r\nContent-Length: 18\r\n\r\npayload=hello-body"
        );
        s.write_all(post_req.as_bytes()).await.unwrap();
        let mut resp_buf = Vec::new();
        s.read_to_end(&mut resp_buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp_buf);
        assert!(
            resp_str.contains("200 OK") && resp_str.contains("accepted"),
            "{resp_str}"
        );
        up_task.await.unwrap();

        // 3. 验证 DomainProxySandbox 自动向子进程注入 HTTP_PROXY / HTTPS_PROXY
        let ws = tempfile::tempdir().unwrap();
        let inner: Arc<dyn ExecutionSandbox> =
            Arc::new(crate::NoopSandbox::new(ws.path()).unwrap());
        let wrapped = DomainProxySandbox::new(
            inner,
            DomainAllowlistPolicy::from_domains(vec!["crates.io".to_owned()]),
        );
        let out = wrapped
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "printf '%s|%s' \"$HTTP_PROXY\" \"$HTTPS_PROXY\"".to_owned(),
                    ],
                    cwd: ws.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(
            out.stdout.starts_with("http://127.0.0.1:"),
            "{:?}",
            out.stdout
        );
        assert!(
            out.stdout.contains("|http://127.0.0.1:"),
            "{:?}",
            out.stdout
        );
    }
}
