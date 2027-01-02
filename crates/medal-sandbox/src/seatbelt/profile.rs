//! macOS Seatbelt SBPL 策略构造、UTF-8 fail-closed 校验与 APFS 大小写不敏感正则转义。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use medal_core::SandboxError;

/// 参数化 macOS Seatbelt SBPL 策略规格（借鉴 Codex `sandbox-exec -D KEY=VALUE` 机制）。
///
/// 所有字面量/子树路径均经 `-D PARAM=VALUE` 绑定为 `(param "...")`，避免路径拼接转义风险；
/// 同时保留 APFS 大小写不敏感正则规则（`(regex #"...")`）以阻断 `.GIT`/`HOOKS`/`.MEDAL` 绕过。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatbeltProfileSpec {
    /// 传给 `/usr/bin/sandbox-exec -p` 的 SBPL 策略正文。
    pub profile: String,
    /// 传给 `/usr/bin/sandbox-exec -D KEY=VALUE` 的参数键值对。
    pub params: Vec<(String, String)>,
}

/// 纯函数：构造 macOS `sandbox-exec` 使用的 SBPL 策略字符串（非 UTF-8 路径 fail-closed 返回 deny-all 策略）。
pub fn build_seatbelt_profile(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    allow_network: bool,
) -> String {
    build_seatbelt_profile_with_options(
        workspace_root,
        extra_writable,
        protected_read_only,
        &[],
        allow_network,
        false,
    )
}

/// 纯函数：构造含敏感凭据拒读与本地 Loopback 精细控制的 macOS SBPL 策略字符串。
pub fn build_seatbelt_profile_with_options(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    denied_read_paths: &[PathBuf],
    allow_network: bool,
    allow_loopback: bool,
) -> String {
    build_seatbelt_profile_full(
        workspace_root,
        extra_writable,
        protected_read_only,
        &[],
        denied_read_paths,
        allow_network,
        allow_loopback,
    )
}

/// 纯函数：构造完整 macOS SBPL 策略字符串（额外支持 `protected_no_unlink` 防 `.git` 重命名/内容篡改）。
#[allow(clippy::too_many_arguments)]
pub fn build_seatbelt_profile_full(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    protected_no_unlink: &[PathBuf],
    denied_read_paths: &[PathBuf],
    allow_network: bool,
    allow_loopback: bool,
) -> String {
    try_build_seatbelt_profile(
        workspace_root,
        extra_writable,
        protected_read_only,
        protected_no_unlink,
        denied_read_paths,
        allow_network,
        allow_loopback,
        false,
    )
    .unwrap_or_else(|_| "(version 1)\n(deny default)\n".to_owned())
}

/// 可失败纯函数：构造基于 `(deny default)` 最小权限白名单的 macOS SBPL 策略。
///
/// - 遇任何非 UTF-8 路径立即返回 `Err(SandboxError::PathResolutionFailed)`（fail-closed）；
/// - 显式支持 `read_only_workspace` 在 OS 层彻底禁止工作区写入；
/// - 对所有只读/拒读/禁止 unlink 保护路径自动生成 APFS 大小写不敏感正则规则。
#[allow(clippy::too_many_arguments)]
pub fn try_build_seatbelt_profile(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    protected_no_unlink: &[PathBuf],
    denied_read_paths: &[PathBuf],
    allow_network: bool,
    allow_loopback: bool,
    read_only_workspace: bool,
) -> Result<String, SandboxError> {
    try_build_seatbelt_profile_with_overrides(
        workspace_root,
        extra_writable,
        protected_read_only,
        protected_no_unlink,
        denied_read_paths,
        &[],
        &[],
        allow_network,
        allow_loopback,
        read_only_workspace,
    )
}

/// 同 [`try_build_seatbelt_profile`]，额外支持 `allow_read_paths`（从默认敏感拒读中精细豁免）与
/// `allow_unix_sockets`（显式放行指定宿主机 Unix Domain Socket 出站连接，如 `docker.sock` 或 `PostgreSQL` socket）。
#[allow(clippy::too_many_arguments)]
pub fn try_build_seatbelt_profile_with_overrides(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    protected_no_unlink: &[PathBuf],
    denied_read_paths: &[PathBuf],
    allow_read_paths: &[PathBuf],
    allow_unix_sockets: &[PathBuf],
    allow_network: bool,
    allow_loopback: bool,
    read_only_workspace: bool,
) -> Result<String, SandboxError> {
    build_seatbelt_profile_internal(
        workspace_root,
        extra_writable,
        protected_read_only,
        protected_no_unlink,
        denied_read_paths,
        allow_read_paths,
        allow_unix_sockets,
        allow_network,
        allow_loopback,
        None,
        read_only_workspace,
        false,
    )
    .map(|spec| spec.profile)
}

/// 可失败纯函数：构造带 `-D KEY=VALUE` 参数化的 [`SeatbeltProfileSpec`]，并支持按单端口锁死本地代理回环。
///
/// - `allow_network == false && allow_loopback == false && allowed_loopback_port == Some(port)` 时，
///   仅放行 `(remote ip "localhost:<port>")` 单向出站连接到白名单代理端口，绝不开放整个 `localhost:*`
///   或 `network-bind`/`network-inbound`。
#[allow(clippy::too_many_arguments)]
pub fn try_build_seatbelt_profile_spec(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    protected_no_unlink: &[PathBuf],
    denied_read_paths: &[PathBuf],
    allow_read_paths: &[PathBuf],
    allow_unix_sockets: &[PathBuf],
    allow_network: bool,
    allow_loopback: bool,
    allowed_loopback_port: Option<u16>,
    read_only_workspace: bool,
) -> Result<SeatbeltProfileSpec, SandboxError> {
    build_seatbelt_profile_internal(
        workspace_root,
        extra_writable,
        protected_read_only,
        protected_no_unlink,
        denied_read_paths,
        allow_read_paths,
        allow_unix_sockets,
        allow_network,
        allow_loopback,
        allowed_loopback_port,
        read_only_workspace,
        true,
    )
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools
)]
fn build_seatbelt_profile_internal(
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    protected_no_unlink: &[PathBuf],
    denied_read_paths: &[PathBuf],
    allow_read_paths: &[PathBuf],
    allow_unix_sockets: &[PathBuf],
    allow_network: bool,
    allow_loopback: bool,
    allowed_loopback_port: Option<u16>,
    read_only_workspace: bool,
    use_params: bool,
) -> Result<SeatbeltProfileSpec, SandboxError> {
    let ws_str = ensure_utf8_path(workspace_root)?;
    let extra_strs = ensure_utf8_paths(extra_writable)?;
    let protected_strs = ensure_utf8_paths(protected_read_only)?;
    let no_unlink_strs = ensure_utf8_paths(protected_no_unlink)?;
    let denied_read_strs = ensure_utf8_paths(denied_read_paths)?;
    let allow_read_strs = ensure_utf8_paths(allow_read_paths)?;
    let allow_socket_strs = ensure_utf8_paths(allow_unix_sockets)?;

    let mut params: Vec<(String, String)> = Vec::new();
    let mut bind_path_expr = |key: String, raw: &str| -> String {
        if use_params {
            params.push((key.clone(), raw.to_owned()));
            format!("(param \"{key}\")")
        } else {
            format!("\"{}\"", escape_sbpl(raw))
        }
    };

    let ws_expr = bind_path_expr("WS_ROOT".to_owned(), ws_str);
    let extra_exprs: Vec<String> = extra_strs
        .iter()
        .enumerate()
        .map(|(i, s)| bind_path_expr(format!("RW_{i}"), s))
        .collect();
    let protected_exprs: Vec<String> = protected_strs
        .iter()
        .enumerate()
        .map(|(i, s)| bind_path_expr(format!("RO_{i}"), s))
        .collect();
    let no_unlink_exprs: Vec<String> = no_unlink_strs
        .iter()
        .enumerate()
        .map(|(i, s)| bind_path_expr(format!("NO_UNLINK_{i}"), s))
        .collect();
    let denied_read_exprs: Vec<String> = denied_read_strs
        .iter()
        .enumerate()
        .map(|(i, s)| bind_path_expr(format!("DENY_READ_{i}"), s))
        .collect();
    let allow_read_exprs: Vec<String> = allow_read_strs
        .iter()
        .enumerate()
        .map(|(i, s)| bind_path_expr(format!("ALLOW_READ_{i}"), s))
        .collect();
    let allow_socket_exprs: Vec<String> = if read_only_workspace {
        Vec::new()
    } else {
        allow_socket_strs
            .iter()
            .enumerate()
            .map(|(i, s)| bind_path_expr(format!("SOCK_{i}"), s))
            .collect()
    };

    let estimated_profile_cap = 2048
        + (extra_strs.len()
            + protected_strs.len() * 2
            + no_unlink_strs.len() * 5
            + denied_read_strs.len() * 2
            + allow_read_strs.len()
            + allow_socket_exprs.len())
            * 160;
    let mut profile = String::with_capacity(estimated_profile_cap);
    profile.push_str(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow process-info* (target same-sandbox))\n\
         (allow signal (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow ipc-posix-shm-read-data)\n\
         (allow system-socket (socket-domain AF_UNIX))\n\
         (allow file-ioctl\n\
             (literal \"/dev/null\")\n\
             (literal \"/dev/zero\")\n\
             (literal \"/dev/tty\")\n\
             (literal \"/dev/dtracehelper\")\n\
         )\n\
         (allow mach-lookup\n\
             (global-name \"com.apple.system.logger\")\n\
             (global-name \"com.apple.system.notification_center\")\n\
             (global-name \"com.apple.system.opendirectoryd.libinfo\")\n\
             (global-name \"com.apple.system.opendirectoryd.membership\")\n\
             (global-name \"com.apple.bsd.dirhelper\")\n\
         )\n\
         (allow file-read*)\n\
         (deny file-write*)\n",
    );

    profile.push_str("(allow file-write*\n");
    profile.push_str("    (literal \"/dev/null\")\n");
    profile.push_str("    (literal \"/dev/zero\")\n");
    profile.push_str("    (literal \"/dev/dtracehelper\")\n");
    if !read_only_workspace {
        let _ = writeln!(profile, "    (subpath {ws_expr})");
    }
    for expr in &extra_exprs {
        let _ = writeln!(profile, "    (subpath {expr})");
    }
    profile.push_str(")\n");
    // 放行 `/dev/fd` 写数据，确保 `/dev/stderr`、`/dev/stdout` 与进程替换 `>(...)` 正常工作
    profile.push_str("(allow file-write-data (subpath \"/dev/fd\"))\n");

    // SBPL 中后出现的 rule 优先级高于前序规则，因此在放行之后叠加 deny：
    // 1. 只读工作区模式显式拒绝整个工作区写入（含 APFS 大小写不敏感正则，即便工作区位于 /tmp 内）；
    // 2. 所有受保护子路径与拒读路径一律叠加精确 subpath 与 APFS 大小写不敏感正则。
    if read_only_workspace || !protected_strs.is_empty() || !denied_read_strs.is_empty() {
        profile.push_str("(deny file-write*\n");
        if read_only_workspace {
            let _ = writeln!(profile, "    (subpath {ws_expr})");
            push_sbpl_case_insensitive_subpath_rule(&mut profile, ws_str);
        }
        for (expr, path_str) in protected_exprs
            .iter()
            .zip(protected_strs.iter())
            .chain(denied_read_exprs.iter().zip(denied_read_strs.iter()))
        {
            let _ = writeln!(profile, "    (subpath {expr})");
            push_sbpl_case_insensitive_subpath_rule(&mut profile, path_str);
        }
        profile.push_str(")\n");
    }

    if !no_unlink_strs.is_empty() {
        // 封堵 `allow_git_write = true` 下 `mv .git .git_orig` 替换目录，以及对 worktree `.git` 文件
        // 执行 `file-write-data` 篡改 `gitdir:` 或修改元数据（对全部条目应用 APFS 大小写不敏感正则）。
        for op in [
            "file-write-unlink",
            "file-write-create",
            "file-write-data",
            "file-write-flags",
            "file-write-mode",
        ] {
            let _ = writeln!(profile, "(deny {op}");
            for (expr, path_str) in no_unlink_exprs.iter().zip(no_unlink_strs.iter()) {
                let _ = writeln!(profile, "    (literal {expr})");
                push_sbpl_case_insensitive_literal_rule(&mut profile, path_str);
            }
            profile.push_str(")\n");
        }
    }

    if !denied_read_strs.is_empty() {
        profile.push_str("(deny file-read*\n");
        for (expr, path_str) in denied_read_exprs.iter().zip(denied_read_strs.iter()) {
            let _ = writeln!(profile, "    (subpath {expr})");
            push_sbpl_case_insensitive_subpath_rule(&mut profile, path_str);
        }
        profile.push_str(")\n");
    }

    if !allow_read_strs.is_empty() {
        // 后置 allow 覆盖前序 deny，实现从默认拒读目录中精细放行子路径（如 `~/.docker/config.json` 或 `~/.kube`）。
        profile.push_str("(allow file-read*\n");
        for (expr, path_str) in allow_read_exprs.iter().zip(allow_read_strs.iter()) {
            let _ = writeln!(profile, "    (subpath {expr})");
            push_sbpl_case_insensitive_subpath_rule(&mut profile, path_str);
        }
        profile.push_str(")\n");
    }

    if allow_network {
        // 仅放行 IP 网络与系统 DNS 解析套接字，严禁使用宽泛 `(allow network*)` 防止连接宿主机
        // SSH_AUTH_SOCK 等 Unix Domain Socket 逃逸。
        profile.push_str("(allow system-socket)\n");
        profile.push_str("(allow network-outbound (remote ip))\n");
        profile.push_str("(allow network-inbound (local ip))\n");
        profile.push_str("(allow network-bind (local ip))\n");
        profile.push_str("(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n");
        profile.push_str(
            "(allow mach-lookup\n\
                 (global-name \"com.apple.mDNSResponder\")\n\
                 (global-name \"com.apple.dnssd.service\")\n\
                 (global-name \"com.apple.SystemConfiguration.configd\")\n\
                 (global-name \"com.apple.SystemConfiguration.DNSConfiguration\")\n\
                 (global-name \"com.apple.TrustEvaluationAgent\")\n\
                 (global-name \"com.apple.trustd\")\n\
                 (global-name \"com.apple.trustd.agent\")\n\
                 (global-name \"com.apple.SecurityServer\")\n\
             )\n",
        );
    } else {
        profile.push_str("(deny network-outbound)\n");
        profile.push_str("(deny network-inbound)\n");
        profile.push_str("(deny network-bind)\n");
        if allow_loopback {
            // 仅放行本机回环（127.0.0.1 / ::1），外网出站/入站与宿主机 Unix Socket 仍保持完全阻断。
            profile.push_str("(allow system-socket)\n");
            profile.push_str("(allow network-bind (local ip \"localhost:*\"))\n");
            profile.push_str("(allow network-inbound (local ip \"localhost:*\"))\n");
            profile.push_str("(allow network-outbound (remote ip \"localhost:*\"))\n");
        } else if let Some(port) = allowed_loopback_port {
            // 受控域名白名单代理模式：仅放行指向本地代理精确单端口的出站 TCP 连接与 TLS 证书信任评估，
            // 禁止监听端口、禁止入站连接、禁止访问宿主机其他本地服务端口。
            profile.push_str("(allow system-socket (socket-domain AF_INET))\n");
            profile.push_str("(allow system-socket (socket-domain AF_INET6))\n");
            let _ = writeln!(
                profile,
                "(allow network-outbound (remote ip \"localhost:{port}\"))"
            );
            profile.push_str(
                "(allow mach-lookup\n\
                     (global-name \"com.apple.TrustEvaluationAgent\")\n\
                     (global-name \"com.apple.trustd\")\n\
                     (global-name \"com.apple.trustd.agent\")\n\
                 )\n",
            );
        }
    }

    if !allow_socket_exprs.is_empty() && !read_only_workspace {
        // 仅放行用户显式配置的宿主机 Unix Domain Socket（置于 network deny 之后使其按需生效）。
        profile.push_str("(allow network-outbound\n");
        for expr in &allow_socket_exprs {
            let _ = writeln!(profile, "    (literal {expr})");
        }
        profile.push_str(")\n");
    }

    Ok(SeatbeltProfileSpec { profile, params })
}

pub(super) fn ensure_utf8_path(path: &Path) -> Result<&str, SandboxError> {
    path.to_str()
        .ok_or_else(|| SandboxError::PathResolutionFailed {
            path: path.to_path_buf(),
            message: "non-UTF-8 path cannot be safely encoded in macOS Seatbelt SBPL profile"
                .to_owned(),
        })
}

fn ensure_utf8_paths(paths: &[PathBuf]) -> Result<Vec<&str>, SandboxError> {
    paths.iter().map(|p| ensure_utf8_path(p)).collect()
}

/// 直接向 SBPL 策略正文写入经 SBPL 转义的 APFS 大小写不敏感子树正则规则（零中间字符串分配）。
fn push_sbpl_case_insensitive_subpath_rule(out: &mut String, path: &str) {
    out.push_str("    (regex #\"^");
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        out.push('/');
    } else {
        push_sbpl_escaped_case_insensitive_ere(out, trimmed);
        out.push_str("($|/)");
    }
    out.push_str("\")\n");
}

/// 直接向 SBPL 策略正文写入经 SBPL 转义的 APFS 大小写不敏感精确路径正则规则（零中间字符串分配）。
fn push_sbpl_case_insensitive_literal_rule(out: &mut String, path: &str) {
    out.push_str("    (regex #\"^");
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        out.push_str("/$");
    } else {
        push_sbpl_escaped_case_insensitive_ere(out, trimmed);
        out.push('$');
    }
    out.push_str("\")\n");
}

fn push_sbpl_escaped_case_insensitive_ere(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if ch.is_ascii_alphabetic() {
            out.push('[');
            out.push(ch.to_ascii_uppercase());
            out.push(ch.to_ascii_lowercase());
            out.push(']');
        } else if ch == '\\' {
            out.push_str("\\\\\\\\");
        } else if ch == '"' {
            out.push_str("\\\"");
        } else if matches!(
            ch,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            out.push_str("\\\\");
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
}

pub(super) fn escape_sbpl(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod profile_equivalence_tests {
    use super::*;

    fn reference_subpath_rule(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        let re = if trimmed.is_empty() && path.starts_with('/') {
            "^/".to_owned()
        } else {
            let mut out = String::from("^");
            for ch in trimmed.chars() {
                if ch.is_ascii_alphabetic() {
                    out.push('[');
                    out.push(ch.to_ascii_uppercase());
                    out.push(ch.to_ascii_lowercase());
                    out.push(']');
                } else if matches!(
                    ch,
                    '.' | '^'
                        | '$'
                        | '*'
                        | '+'
                        | '?'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '|'
                        | '\\'
                ) {
                    out.push('\\');
                    out.push(ch);
                } else {
                    out.push(ch);
                }
            }
            out.push_str("($|/)");
            out
        };
        format!("    (regex #\"{}\")\n", escape_sbpl(&re))
    }

    fn reference_literal_rule(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        let re = if trimmed.is_empty() && path.starts_with('/') {
            "^/$".to_owned()
        } else {
            let mut out = String::from("^");
            for ch in trimmed.chars() {
                if ch.is_ascii_alphabetic() {
                    out.push('[');
                    out.push(ch.to_ascii_uppercase());
                    out.push(ch.to_ascii_lowercase());
                    out.push(']');
                } else if matches!(
                    ch,
                    '.' | '^'
                        | '$'
                        | '*'
                        | '+'
                        | '?'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '|'
                        | '\\'
                ) {
                    out.push('\\');
                    out.push(ch);
                } else {
                    out.push(ch);
                }
            }
            out.push('$');
            out
        };
        format!("    (regex #\"{}\")\n", escape_sbpl(&re))
    }

    #[test]
    fn single_pass_sbpl_regex_writer_matches_two_step_escaping() {
        for path in [
            "/",
            "///",
            "/Users/alice/.git",
            "/tmp/a.b+c?d(e)[f]{g}|h^i$j*k",
            "/tmp/quote\"and\\slash/中文路径",
            "/private/var/folders/xx/dir/",
        ] {
            let mut sub = String::new();
            push_sbpl_case_insensitive_subpath_rule(&mut sub, path);
            assert_eq!(sub, reference_subpath_rule(path), "subpath for {path}");

            let mut lit = String::new();
            push_sbpl_case_insensitive_literal_rule(&mut lit, path);
            assert_eq!(lit, reference_literal_rule(path), "literal for {path}");
        }
    }
}
