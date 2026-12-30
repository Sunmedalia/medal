//! macOS 原生 Seatbelt（`/usr/bin/sandbox-exec`）OS 级最小权限安全沙箱实现。
//!
//! 采用 `(deny default)` 最小授权 SBPL 白名单基线：
//! - 仅放行常规开发者工具链必需的 `process-exec`、`process-fork`、`sysctl-read`、
//!   沙箱内进程信号（`(target same-sandbox)`）、受控最小 `mach-lookup` 与受限文件读写；
//! - 默认彻底封堵 `appleevent-send`（`osascript`）、`user-preference-write`（`defaults write`）、
//!   高危 Mach 服务（剪贴板 `com.apple.pasteboard*`、`LaunchServices`、`cfprefsd`）及跨进程信号；
//! - 对 `.git`（含 APFS 大小写不敏感变体 `.GIT`/`HOOKS`/`CONFIG` 与 worktree `.git` 文件）与
//!   敏感凭据路径强制只读/拒读，对非 UTF-8 路径 fail-closed 报错拒绝执行。

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, SandboxError};
use tokio_util::sync::CancellationToken;

use crate::env::{
    SandboxEnvPolicy, canonicalize_or_parent, default_denied_read_paths, resolve_git_worktree_info,
};
use crate::path_guard::WorkspacePathGuard;
use crate::process::ResourceLimits;

/// macOS 内置 Seatbelt 执行器路径。
pub const SEATBELT_BINARY_PATH: &str = "/usr/bin/sandbox-exec";

/// 对 macOS Seatbelt (`/usr/bin/sandbox-exec`) 执行运行态冒烟探测后的健康状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatbeltHealth {
    /// `/usr/bin/sandbox-exec` 存在且实测可正常施加 SBPL 策略并执行子进程。
    Ready {
        /// Seatbelt 二进制路径（`/usr/bin/sandbox-exec`）。
        binary: PathBuf,
    },
    /// `/usr/bin/sandbox-exec` 缺失。
    Missing,
    /// 处于嵌套沙箱或内核拒绝施加 Seatbelt 策略（常见于 `sandbox_apply: Operation not permitted`）。
    NestedOrRestricted {
        /// Seatbelt 二进制路径。
        binary: PathBuf,
        /// 探测子进程返回的错误输出。
        stderr: String,
    },
    /// 探测执行失败或当前非 macOS 平台。
    ExecutionFailed {
        /// 失败原因详情。
        detail: String,
    },
}

/// [`SeatbeltSandbox`] 的可定制策略参数。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SeatbeltConfig {
    /// 是否将工作区以 OS 级只读模式保护（对应 `--sandbox read-only`，禁止一切工作区写入）。
    pub read_only_workspace: bool,
    /// 除工作区与 `/dev/null` 外允许写入的额外目录（默认包含 `/tmp` 等系统临时目录）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区外允许工具只读访问的额外根目录（如会话工具截断输出落盘目录 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内部强制保持只读的子路径（默认保护 `.git` 目录防止子进程篡改 Git 元数据或 hooks）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 禁止重命名/删除/重建/篡改内容的字面量路径（例如开启 `allow_git_write` 时锁定 `.git`）。
    pub protected_no_unlink_paths: Vec<PathBuf>,
    /// 拒绝子进程读取与写入的宿主机敏感路径（如 `~/.ssh`、`~/.aws`、`~/.medal/auth.json`）。
    pub denied_read_paths: Vec<PathBuf>,
    /// 是否自动附加默认敏感凭据目录拒读清单（默认 `true`）。
    pub deny_default_secret_reads: bool,
    /// 在阻断外网（`allow_network == false`）时是否允许访问本地回环地址 `localhost:*`（默认 `false`）。
    pub allow_loopback: bool,
    /// 子进程环境变量脱敏策略（默认移除常见 API Key 与凭据环境变量）。
    pub env_policy: SandboxEnvPolicy,
    /// 子进程资源限额配置（Unix 上通过零 `unsafe` 的 POSIX `ulimit` 包装施加）。
    pub resource_limits: ResourceLimits,
    /// 若设置为 `Some(bool)`，将强制覆盖单次命令请求的网络开关。
    pub allow_network_override: Option<bool>,
}

impl Default for SeatbeltConfig {
    fn default() -> Self {
        let mut paths = vec![PathBuf::from("/tmp"), PathBuf::from("/private/tmp")];
        let env_tmp = std::env::temp_dir();
        if let Ok(canon) = std::fs::canonicalize(&env_tmp) {
            if !paths.contains(&canon) {
                paths.push(canon);
            }
        } else if !paths.contains(&env_tmp) {
            paths.push(env_tmp);
        }
        Self {
            read_only_workspace: false,
            extra_writable_paths: paths,
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: vec![PathBuf::from(".git")],
            protected_no_unlink_paths: Vec::new(),
            denied_read_paths: Vec::new(),
            deny_default_secret_reads: true,
            allow_loopback: false,
            env_policy: SandboxEnvPolicy::default(),
            resource_limits: ResourceLimits::default(),
            allow_network_override: None,
        }
    }
}

/// 基于 macOS Seatbelt 的进程沙箱（非 macOS 平台调用 `exec` 将明确返回 `Unsupported`）。
#[derive(Debug, Clone)]
pub struct SeatbeltSandbox {
    guard: WorkspacePathGuard,
    config: SeatbeltConfig,
}

impl SeatbeltSandbox {
    /// 构造绑定到指定工作区与配置的 [`SeatbeltSandbox`]（遇非 UTF-8 路径 fail-closed 报错）。
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: SeatbeltConfig,
    ) -> Result<Self, SandboxError> {
        let guard = WorkspacePathGuard::new(workspace_root)?
            .with_read_only_roots(config.extra_read_only_paths.clone());
        let canon_ws = guard.canonical_root().to_path_buf();
        ensure_utf8_path(&canon_ws)?;

        // 尽量规范化额外可写目录（含尚不存在但父目录带软链接如 /var -> /private/var 的路径）
        config.extra_writable_paths = config
            .extra_writable_paths
            .into_iter()
            .map(|p| canonicalize_or_parent(&p))
            .collect();

        let dot_git = canon_ws.join(".git");
        let resolved_subpaths: Vec<PathBuf> = config
            .protected_read_only_subpaths
            .into_iter()
            .map(|p| {
                let joined = if p.is_absolute() { p } else { canon_ws.join(p) };
                canonicalize_or_parent(&joined)
            })
            .collect();
        let whole_git_protected = resolved_subpaths.iter().any(|p| p == &dot_git);
        let partial_git_protected = resolved_subpaths
            .iter()
            .any(|p| p.starts_with(&dot_git) && p != &dot_git);
        config.protected_read_only_subpaths = resolved_subpaths;

        config.protected_no_unlink_paths = config
            .protected_no_unlink_paths
            .into_iter()
            .map(|p| {
                let joined = if p.is_absolute() { p } else { canon_ws.join(p) };
                canonicalize_or_parent(&joined)
            })
            .collect();

        // 处理 Git worktree / submodule 的 `.git` 文件：
        // 1. 始终加入只读与禁止写入/删除保护（阻断原地改写 `gitdir:`）；
        // 2. 保护指向的真实 `gitdir` 与 `commondir`。
        if let Some(wt) = resolve_git_worktree_info(&canon_ws) {
            if !config
                .protected_read_only_subpaths
                .contains(&wt.dot_git_file)
            {
                config
                    .protected_read_only_subpaths
                    .push(wt.dot_git_file.clone());
            }
            if !config.protected_no_unlink_paths.contains(&wt.dot_git_file) {
                config.protected_no_unlink_paths.push(wt.dot_git_file);
            }
            for git_target in std::iter::once(wt.gitdir).chain(wt.commondir) {
                if whole_git_protected || !partial_git_protected {
                    if !config.protected_read_only_subpaths.contains(&git_target) {
                        config.protected_read_only_subpaths.push(git_target);
                    }
                } else {
                    if !config.protected_no_unlink_paths.contains(&git_target) {
                        config.protected_no_unlink_paths.push(git_target.clone());
                    }
                    for rel in ["hooks", "config", "config.worktree", "info/attributes"] {
                        let sub = canonicalize_or_parent(&git_target.join(rel));
                        if !config.protected_read_only_subpaths.contains(&sub) {
                            config.protected_read_only_subpaths.push(sub);
                        }
                    }
                }
            }
        }

        // 额外只读根目录（如位于系统临时目录下的 spill_dir）同步加入 OS 级只读保护，
        // 覆盖 extra_writable_paths 中的父级临时目录写权限。
        for ro_root in guard.extra_read_only_roots() {
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }

        // 合并默认与自定义的敏感凭据拒读路径，并排除与工作区重叠的条目避免自锁。
        let mut denied_reads = Vec::new();
        let extra_denied = std::mem::take(&mut config.denied_read_paths);
        let default_denied = if config.deny_default_secret_reads {
            default_denied_read_paths(&canon_ws)
        } else {
            Vec::new()
        };
        for raw in default_denied.into_iter().chain(extra_denied) {
            let resolved = canonicalize_or_parent(&raw);
            if resolved.starts_with(&canon_ws) || canon_ws.starts_with(&resolved) {
                continue;
            }
            if !denied_reads.contains(&resolved) {
                denied_reads.push(resolved);
            }
        }
        config.denied_read_paths = denied_reads;

        // 构造期立即校验所有将进入 SBPL 的路径均为合法 UTF-8，确保 fail-closed
        for path in config
            .extra_writable_paths
            .iter()
            .chain(config.protected_read_only_subpaths.iter())
            .chain(config.protected_no_unlink_paths.iter())
            .chain(config.denied_read_paths.iter())
        {
            ensure_utf8_path(path)?;
        }

        Ok(Self { guard, config })
    }

    /// 返回绑定到当前沙箱的配置只读引用。
    pub const fn config(&self) -> &SeatbeltConfig {
        &self.config
    }
}

/// 在当前 macOS 宿主上执行真实的 `/usr/bin/sandbox-exec` 冒烟探测（供 `medal doctor` 调用），
/// 可准确识别二进制缺失、嵌套沙箱受限（`Operation not permitted`）与其他执行失败。
pub fn probe_seatbelt_health(workspace_root: &Path) -> SeatbeltHealth {
    #[cfg(target_os = "macos")]
    {
        let binary = PathBuf::from(SEATBELT_BINARY_PATH);
        if !binary.is_file() {
            return SeatbeltHealth::Missing;
        }
        let resolved_ws = canonicalize_or_parent(workspace_root);
        let profile = match try_build_seatbelt_profile(
            &resolved_ws,
            &[],
            &[],
            &[],
            &[],
            false,
            false,
            true,
        ) {
            Ok(p) => p,
            Err(err) => {
                return SeatbeltHealth::ExecutionFailed {
                    detail: format!("failed to build Seatbelt probe profile: {err}"),
                };
            }
        };

        let mut cmd = std::process::Command::new(&binary);
        cmd.arg("-p")
            .arg(&profile)
            .arg("--")
            .arg("/bin/sh")
            .arg("-c")
            .arg("true");
        match cmd.output() {
            Ok(out) => classify_seatbelt_probe_output(
                &binary,
                out.status.success(),
                &String::from_utf8_lossy(&out.stderr),
            ),
            Err(err) => SeatbeltHealth::ExecutionFailed {
                detail: format!("failed to invoke '{}': {err}", binary.display()),
            },
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = workspace_root;
        SeatbeltHealth::ExecutionFailed {
            detail: format!(
                "Seatbelt is only supported on macOS (current OS: {})",
                std::env::consts::OS
            ),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn classify_seatbelt_probe_output(binary: &Path, success: bool, stderr: &str) -> SeatbeltHealth {
    if success {
        return SeatbeltHealth::Ready {
            binary: binary.to_path_buf(),
        };
    }

    let trimmed = stderr.trim();
    let lower = trimmed.to_ascii_lowercase();
    let looks_nested_or_restricted = lower.contains("operation not permitted")
        || lower.contains("sandbox_apply")
        || lower.contains("already sandboxed")
        || lower.contains("not permitted")
        || lower.contains("eperm");
    if looks_nested_or_restricted {
        return SeatbeltHealth::NestedOrRestricted {
            binary: binary.to_path_buf(),
            stderr: if trimmed.is_empty() {
                "sandbox_apply failed: Operation not permitted".to_owned()
            } else {
                trimmed.to_owned()
            },
        };
    }

    SeatbeltHealth::ExecutionFailed {
        detail: if trimmed.is_empty() {
            "sandbox-exec probe exited with non-zero status".to_owned()
        } else {
            trimmed.to_owned()
        },
    }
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
/// - 对包含 `.git` 组件的保护路径自动生成 APFS 大小写不敏感正则规则。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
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
    let ws_str = ensure_utf8_path(workspace_root)?;
    let extra_strs = ensure_utf8_paths(extra_writable)?;
    let protected_strs = ensure_utf8_paths(protected_read_only)?;
    let no_unlink_strs = ensure_utf8_paths(protected_no_unlink)?;
    let denied_read_strs = ensure_utf8_paths(denied_read_paths)?;

    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow process-info* (target same-sandbox))\n\
         (allow signal (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow ipc-posix-shm-read-data)\n\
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
        let _ = writeln!(profile, "    (subpath \"{}\")", escape_sbpl(ws_str));
    }
    for path_str in &extra_strs {
        let _ = writeln!(profile, "    (subpath \"{}\")", escape_sbpl(path_str));
    }
    profile.push_str(")\n");

    // SBPL 中后出现的 rule 优先级高于前序规则，因此在放行之后叠加 deny：
    // 1. 只读工作区模式显式拒绝整个工作区写入（即便工作区位于 /tmp 或 $TMPDIR 内）；
    // 2. `.git` 等敏感子路径与拒读路径施加只读 carve-out（含 APFS 大小写不敏感正则）。
    if read_only_workspace || !protected_strs.is_empty() || !denied_read_strs.is_empty() {
        profile.push_str("(deny file-write*\n");
        if read_only_workspace {
            let _ = writeln!(profile, "    (subpath \"{}\")", escape_sbpl(ws_str));
        }
        for (raw_path, path_str) in protected_read_only
            .iter()
            .zip(protected_strs.iter())
            .chain(denied_read_paths.iter().zip(denied_read_strs.iter()))
        {
            let _ = writeln!(profile, "    (subpath \"{}\")", escape_sbpl(path_str));
            if contains_git_component(raw_path) {
                let re = case_insensitive_subpath_regex(path_str);
                let _ = writeln!(profile, "    (regex #\"{}\")", escape_sbpl(&re));
            }
        }
        profile.push_str(")\n");
    }

    if !no_unlink_strs.is_empty() {
        // 封堵 `allow_git_write = true` 下 `mv .git .git_orig` 替换目录，以及对 worktree `.git` 文件
        // 执行 `file-write-data` 篡改 `gitdir:` 或修改元数据。
        for op in [
            "file-write-unlink",
            "file-write-create",
            "file-write-data",
            "file-write-flags",
            "file-write-mode",
        ] {
            let _ = writeln!(profile, "(deny {op}");
            for (raw_path, path_str) in protected_no_unlink.iter().zip(no_unlink_strs.iter()) {
                let _ = writeln!(profile, "    (literal \"{}\")", escape_sbpl(path_str));
                if contains_git_component(raw_path) {
                    let re = case_insensitive_literal_regex(path_str);
                    let _ = writeln!(profile, "    (regex #\"{}\")", escape_sbpl(&re));
                }
            }
            profile.push_str(")\n");
        }
    }

    if !denied_read_strs.is_empty() {
        profile.push_str("(deny file-read*\n");
        for path_str in &denied_read_strs {
            let _ = writeln!(profile, "    (subpath \"{}\")", escape_sbpl(path_str));
        }
        profile.push_str(")\n");
    }

    if allow_network {
        profile.push_str("(allow network*)\n");
        profile.push_str("(allow system-socket)\n");
        profile.push_str(
            "(allow mach-lookup\n\
                 (global-name \"com.apple.mDNSResponder\")\n\
                 (global-name \"com.apple.dnssd.service\")\n\
                 (global-name \"com.apple.SystemConfiguration.configd\")\n\
                 (global-name \"com.apple.TrustEvaluationAgent\")\n\
             )\n",
        );
    } else {
        profile.push_str("(deny network-outbound)\n");
        profile.push_str("(deny network-inbound)\n");
        profile.push_str("(deny network-bind)\n");
        if allow_loopback {
            // 仅放行本机回环（127.0.0.1 / ::1），外网出站/入站仍保持完全阻断。
            profile.push_str("(allow system-socket)\n");
            profile.push_str("(allow network-bind (local ip \"localhost:*\"))\n");
            profile.push_str("(allow network-inbound (local ip \"localhost:*\"))\n");
            profile.push_str("(allow network-outbound (remote ip \"localhost:*\"))\n");
        }
    }

    Ok(profile)
}

fn ensure_utf8_path(path: &Path) -> Result<&str, SandboxError> {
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

fn contains_git_component(path: &Path) -> bool {
    path.components().any(|comp| {
        matches!(comp, Component::Normal(seg) if seg.to_str().is_some_and(|s| s.eq_ignore_ascii_case(".git")))
    })
}

/// 将绝对路径转换为 APFS 大小写不敏感的 POSIX ERE 正则（匹配路径自身及所有子路径 `($|/)`）。
fn case_insensitive_subpath_regex(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let mut out = String::with_capacity(trimmed.len() * 3 + 8);
    out.push('^');
    push_case_insensitive_ere(&mut out, trimmed);
    out.push_str("($|/)");
    out
}

/// 将绝对路径转换为 APFS 大小写不敏感的 POSIX ERE 精确匹配正则（仅匹配路径本身）。
fn case_insensitive_literal_regex(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let mut out = String::with_capacity(trimmed.len() * 3 + 4);
    out.push('^');
    push_case_insensitive_ere(&mut out, trimmed);
    out.push('$');
    out
}

fn push_case_insensitive_ere(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if ch.is_ascii_alphabetic() {
            out.push('[');
            out.push(ch.to_ascii_uppercase());
            out.push(ch.to_ascii_lowercase());
            out.push(']');
        } else if matches!(
            ch,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
}

fn escape_sbpl(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

#[async_trait]
impl ExecutionSandbox for SeatbeltSandbox {
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        if self.config.read_only_workspace && access == PathAccess::Write {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox is configured in read-only workspace mode".to_owned(),
            });
        }
        self.guard.validate(path, access)
    }

    fn open_file_read(&self, path: &Path) -> Result<(PathBuf, std::fs::File), SandboxError> {
        self.guard.open_file_read(path)
    }

    fn write_file_atomic(&self, path: &Path, data: &[u8]) -> Result<PathBuf, SandboxError> {
        if self.config.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox is configured in read-only workspace mode".to_owned(),
            });
        }
        self.guard.write_file_atomic(path, data)
    }

    #[cfg(target_os = "macos")]
    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_seatbelt_command(&spec)?;
        crate::process::run_command(cmd, spec.timeout, cancel).await
    }

    #[cfg(target_os = "macos")]
    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_seatbelt_command(&spec)?;
        crate::process::run_command_streaming(cmd, spec.timeout, cancel, Some(on_chunk)).await
    }

    #[cfg(not(target_os = "macos"))]
    async fn exec(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "SeatbeltSandbox is only supported on macOS".to_owned(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    async fn exec_streaming(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
        _on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "SeatbeltSandbox is only supported on macOS".to_owned(),
        })
    }
}

#[cfg(target_os = "macos")]
impl SeatbeltSandbox {
    fn build_seatbelt_command(
        &self,
        spec: &CommandSpec,
    ) -> Result<tokio::process::Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let allow_network = self
            .config
            .allow_network_override
            .unwrap_or(spec.allow_network);
        let profile = try_build_seatbelt_profile(
            self.guard.canonical_root(),
            &self.config.extra_writable_paths,
            &self.config.protected_read_only_subpaths,
            &self.config.protected_no_unlink_paths,
            &self.config.denied_read_paths,
            allow_network,
            self.config.allow_loopback,
            self.config.read_only_workspace,
        )?;

        let (program, prog_args) = self
            .config
            .resource_limits
            .wrap_command(&spec.program, &spec.args);

        let mut cmd = tokio::process::Command::new(SEATBELT_BINARY_PATH);
        cmd.arg("-p")
            .arg(&profile)
            .arg("--")
            .arg(&program)
            .args(&prog_args)
            .current_dir(safe_cwd);
        crate::env::apply_scrubbed_env_clear_for_network(
            &mut cmd,
            &self.config.env_policy,
            &spec.env,
            allow_network,
        );
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn builds_deny_default_sbpl_profile_with_escaping_git_case_insensitive_and_network_toggle() {
        let ws = Path::new(r#"/tmp/my "work"\dir"#);
        let extra = vec![PathBuf::from("/private/tmp")];
        let protected = vec![PathBuf::from(r#"/tmp/my "work"\dir/.git"#)];

        let no_net = build_seatbelt_profile(ws, &extra, &protected, false);
        assert!(no_net.contains("(deny default)"));
        assert!(!no_net.contains("(allow default)"));
        assert!(no_net.contains("(allow process-exec)"));
        assert!(no_net.contains("(allow process-fork)"));
        assert!(no_net.contains("(allow signal (target same-sandbox))"));
        assert!(!no_net.contains("appleevent-send"));
        assert!(!no_net.contains("user-preference-write"));
        assert!(!no_net.contains("pasteboard"));
        assert!(no_net.contains("(deny file-write*)"));
        assert!(no_net.contains(r#"(literal "/dev/null")"#));
        assert!(no_net.contains(r#"(subpath "/tmp/my \"work\"\\dir")"#));
        assert!(no_net.contains(r#"(subpath "/private/tmp")"#));
        assert!(no_net.contains(r#"(subpath "/tmp/my \"work\"\\dir/.git")"#));
        assert!(no_net.contains(r"[Gg][Ii][Tt]($|/)"));

        let allow_pos = no_net.find("(allow file-write*").unwrap();
        let ro_deny_pos = no_net.rfind("(deny file-write*").unwrap();
        assert!(ro_deny_pos > allow_pos);

        assert!(no_net.contains("(deny network-outbound)"));
        assert!(no_net.contains("(deny network-inbound)"));
        assert!(no_net.contains("(deny network-bind)"));

        let with_net = build_seatbelt_profile(ws, &extra, &protected, true);
        assert!(with_net.contains("(allow network*)"));
        assert!(!with_net.contains("(deny network-outbound)"));
    }

    #[test]
    fn read_only_workspace_denies_workspace_writes_in_sbpl_and_host_api() {
        let ws = tempdir().unwrap();
        let sb = SeatbeltSandbox::new(
            ws.path(),
            SeatbeltConfig {
                read_only_workspace: true,
                ..SeatbeltConfig::default()
            },
        )
        .unwrap();

        assert!(
            sb.write_file_atomic(Path::new("blocked.txt"), b"x")
                .is_err()
        );
        assert!(
            sb.validate_path(Path::new("blocked.txt"), PathAccess::Write)
                .is_err()
        );

        let profile = try_build_seatbelt_profile(
            sb.guard.canonical_root(),
            &sb.config().extra_writable_paths,
            &sb.config().protected_read_only_subpaths,
            &sb.config().protected_no_unlink_paths,
            &sb.config().denied_read_paths,
            false,
            false,
            true,
        )
        .unwrap();
        let ws_rule = format!(
            "(subpath \"{}\")",
            escape_sbpl(sb.guard.canonical_root().to_str().unwrap())
        );
        let allow_pos = profile.find("(allow file-write*").unwrap();
        let deny_pos = profile.rfind("(deny file-write*").unwrap();
        let ws_deny_pos = profile.rfind(&ws_rule).unwrap();
        assert!(deny_pos > allow_pos);
        assert!(ws_deny_pos > deny_pos);
    }

    #[test]
    fn worktree_dot_git_file_gets_write_data_and_gitdir_protection() {
        let tmp = tempdir().unwrap();
        let main_git = tmp.path().join("main/.git");
        let wt_gitdir = main_git.join("worktrees/feat");
        let wt_ws = tmp.path().join("wt_feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_ws).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_ws.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        let sb = SeatbeltSandbox::new(
            &wt_ws,
            SeatbeltConfig {
                protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
                protected_no_unlink_paths: vec![PathBuf::from(".git")],
                ..SeatbeltConfig::default()
            },
        )
        .unwrap();

        let canon_dot_git = std::fs::canonicalize(wt_ws.join(".git")).unwrap();
        let canon_gitdir = std::fs::canonicalize(&wt_gitdir).unwrap();
        let canon_main_git = std::fs::canonicalize(&main_git).unwrap();

        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_dot_git)
        );
        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_gitdir.join("hooks"))
        );
        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_main_git.join("hooks"))
        );

        let profile = try_build_seatbelt_profile(
            sb.guard.canonical_root(),
            &sb.config().extra_writable_paths,
            &sb.config().protected_read_only_subpaths,
            &sb.config().protected_no_unlink_paths,
            &sb.config().denied_read_paths,
            false,
            false,
            false,
        )
        .unwrap();
        assert!(profile.contains("(deny file-write-data\n"));
        assert!(profile.contains("(deny file-write-unlink\n"));
        assert!(profile.contains("(deny file-write-create\n"));
        assert!(profile.contains(r"[Gg][Ii][Tt]$"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_fail_closed_in_seatbelt_profile_and_constructor() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let bad_bytes = b"/tmp/bad-\xFF-path";
        let bad_path = Path::new(OsStr::from_bytes(bad_bytes));

        assert!(matches!(
            try_build_seatbelt_profile(bad_path, &[], &[], &[], &[], false, false, false),
            Err(SandboxError::PathResolutionFailed { .. })
        ));
        assert!(matches!(
            try_build_seatbelt_profile(
                Path::new("/tmp/ws"),
                &[],
                &[bad_path.to_path_buf()],
                &[],
                &[],
                false,
                false,
                false
            ),
            Err(SandboxError::PathResolutionFailed { .. })
        ));
        // 兼容层字符串构造函数也必须 fail-closed 退化为 deny-all
        assert_eq!(
            build_seatbelt_profile(bad_path, &[], &[], false),
            "(version 1)\n(deny default)\n"
        );

        let ws = tempdir().unwrap();
        let res = SeatbeltSandbox::new(
            ws.path(),
            SeatbeltConfig {
                denied_read_paths: vec![bad_path.to_path_buf()],
                ..SeatbeltConfig::default()
            },
        );
        assert!(matches!(
            res,
            Err(SandboxError::PathResolutionFailed { .. })
        ));
    }

    #[test]
    fn classifies_seatbelt_health_probe_outcomes() {
        let bin = Path::new(SEATBELT_BINARY_PATH);
        assert_eq!(
            classify_seatbelt_probe_output(bin, true, ""),
            SeatbeltHealth::Ready {
                binary: bin.to_path_buf()
            }
        );
        assert_eq!(
            classify_seatbelt_probe_output(
                bin,
                false,
                "sandbox-exec: sandbox_apply: Operation not permitted\n"
            ),
            SeatbeltHealth::NestedOrRestricted {
                binary: bin.to_path_buf(),
                stderr: "sandbox-exec: sandbox_apply: Operation not permitted".to_owned(),
            }
        );
        assert_eq!(
            classify_seatbelt_probe_output(bin, false, "profile syntax error"),
            SeatbeltHealth::ExecutionFailed {
                detail: "profile syntax error".to_owned(),
            }
        );
    }

    #[test]
    fn extra_read_only_paths_are_carved_out_in_seatbelt_profile() {
        let ws = tempdir().unwrap();
        let spill = tempdir().unwrap();
        let canon_spill = std::fs::canonicalize(spill.path()).unwrap();

        let sb = SeatbeltSandbox::new(
            ws.path(),
            SeatbeltConfig {
                extra_read_only_paths: vec![spill.path().to_path_buf()],
                ..SeatbeltConfig::default()
            },
        )
        .unwrap();

        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_spill)
        );
        let profile = build_seatbelt_profile(
            sb.guard.canonical_root(),
            &sb.config().extra_writable_paths,
            &sb.config().protected_read_only_subpaths,
            false,
        );
        let allow_pos = profile.find("(allow file-write*").unwrap();
        let deny_pos = profile.rfind("(deny file-write*").unwrap();
        let spill_rule = format!(
            "(subpath \"{}\")",
            escape_sbpl(canon_spill.to_str().unwrap())
        );
        let spill_pos = profile.rfind(&spill_rule).unwrap();
        assert!(deny_pos > allow_pos);
        assert!(spill_pos > deny_pos);
    }

    #[test]
    fn seatbelt_hardening_denies_secret_reads_and_allows_loopback_without_external_net() {
        let ws = Path::new("/tmp/ws");
        let extra = vec![PathBuf::from("/private/tmp")];
        let protected = vec![
            PathBuf::from("/tmp/ws/.git/hooks"),
            PathBuf::from("/tmp/ws/.git/config"),
        ];
        let denied_reads = vec![
            PathBuf::from("/Users/alice/.ssh"),
            PathBuf::from("/Users/alice/.medal/auth.json"),
        ];

        let profile =
            build_seatbelt_profile_with_options(ws, &extra, &protected, &denied_reads, false, true);
        assert!(profile.contains("(deny file-read*\n"));
        assert!(profile.contains(r#"(subpath "/Users/alice/.ssh")"#));
        assert!(profile.contains(r#"(subpath "/Users/alice/.medal/auth.json")"#));
        assert!(profile.contains(r#"(subpath "/tmp/ws/.git/hooks")"#));
        assert!(profile.contains(r#"(subpath "/tmp/ws/.git/config")"#));
        assert!(profile.contains(r"[Gg][Ii][Tt]/[Hh][Oo][Oo][Kk][Ss]($|/)"));
        assert!(profile.contains(r"[Gg][Ii][Tt]/[Cc][Oo][Nn][Ff][Ii][Gg]($|/)"));

        let deny_net_pos = profile.find("(deny network-outbound)").unwrap();
        let allow_bind_pos = profile
            .find("(allow network-bind (local ip \"localhost:*\"))")
            .unwrap();
        let allow_in_pos = profile
            .find("(allow network-inbound (local ip \"localhost:*\"))")
            .unwrap();
        let allow_out_pos = profile
            .find("(allow network-outbound (remote ip \"localhost:*\"))")
            .unwrap();
        assert!(allow_bind_pos > deny_net_pos);
        assert!(allow_in_pos > deny_net_pos);
        assert!(allow_out_pos > deny_net_pos);

        let strict = build_seatbelt_profile_with_options(
            ws,
            &extra,
            &protected,
            &denied_reads,
            false,
            false,
        );
        assert!(!strict.contains("localhost:*"));

        let no_unlink = build_seatbelt_profile_full(
            ws,
            &extra,
            &protected,
            &[PathBuf::from("/tmp/ws/.git")],
            &denied_reads,
            false,
            true,
        );
        assert!(no_unlink.contains("(deny file-write-unlink"));
        assert!(no_unlink.contains("(deny file-write-create"));
        assert!(no_unlink.contains("(deny file-write-data"));
        assert!(no_unlink.contains(r#"(literal "/tmp/ws/.git")"#));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "macOS Seatbelt cannot nest inside an outer sandbox"]
    #[allow(clippy::too_many_lines)]
    fn live_seatbelt_enforces_minimal_whitelist_blocks_escapes_and_allows_dev_tools() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();

        // 0. 活体健康探测在非嵌套环境下必须返回 Ready
        assert!(matches!(
            probe_seatbelt_health(ws.path()),
            SeatbeltHealth::Ready { .. }
        ));

        let sb = SeatbeltSandbox::new(
            ws.path(),
            SeatbeltConfig {
                extra_writable_paths: vec![],
                ..SeatbeltConfig::default()
            },
        )
        .unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. 正常命令与工作区内写入放行，工作区外写入被拒
        let out = rt
            .block_on(sb.exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "echo hi && ls >/dev/null && touch inside.txt && touch \"$1/blocked.txt\""
                            .to_owned(),
                        "sh".to_owned(),
                        outside.path().display().to_string(),
                    ],
                    cwd: ws.path().to_path_buf(),
                    env: std::collections::BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            ))
            .unwrap();
        assert!(out.stdout.contains("hi"), "stdout: {}", out.stdout);
        assert!(ws.path().join("inside.txt").exists(), "{}", out.stderr);
        assert!(!outside.path().join("blocked.txt").exists());
        assert_ne!(out.exit_code, Some(0));

        // 2. APFS 大小写变体 `.GIT/HOOKS` 写入被拒
        let git_case = rt
            .block_on(sb.exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "touch .GIT/HOOKS/pwn".to_owned()],
                    cwd: ws.path().to_path_buf(),
                    env: std::collections::BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            ))
            .unwrap();
        assert_ne!(git_case.exit_code, Some(0));
        assert!(!ws.path().join(".git/hooks/pwn").exists());

        // 3. `defaults write`、`pbpaste`、`osascript` 全部被 (deny default) 拦截
        for blocked_cmd in [
            "defaults write com.medal.sandbox.test key val",
            "pbpaste",
            "osascript -e 'tell application \"Finder\" to count of windows'",
        ] {
            let res = rt
                .block_on(sb.exec(
                    CommandSpec {
                        program: "/bin/sh".to_owned(),
                        args: vec!["-c".to_owned(), blocked_cmd.to_owned()],
                        cwd: ws.path().to_path_buf(),
                        env: std::collections::BTreeMap::new(),
                        timeout: std::time::Duration::from_secs(5),
                        allow_network: false,
                    },
                    CancellationToken::new(),
                ))
                .unwrap();
            assert_ne!(
                res.exit_code,
                Some(0),
                "expected Seatbelt to block `{blocked_cmd}`, got exit 0 (stdout={:?}, stderr={:?})",
                res.stdout,
                res.stderr
            );
        }

        // 4. `read_only_workspace: true` 在 OS 层阻止工作区写入
        let ro_sb = SeatbeltSandbox::new(
            ws.path(),
            SeatbeltConfig {
                read_only_workspace: true,
                extra_writable_paths: vec![],
                ..SeatbeltConfig::default()
            },
        )
        .unwrap();
        let ro_res = rt
            .block_on(ro_sb.exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "touch ro_fail.txt".to_owned()],
                    cwd: ws.path().to_path_buf(),
                    env: std::collections::BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            ))
            .unwrap();
        assert_ne!(ro_res.exit_code, Some(0));
        assert!(!ws.path().join("ro_fail.txt").exists());
    }
}
