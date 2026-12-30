//! macOS 原生 Seatbelt（`/usr/bin/sandbox-exec`）OS 级安全沙箱实现。
//!
//! 通过动态生成 SBPL（Sandbox Profile Language）策略限制：
//! - 全局默认拒绝文件写入（`(deny file-write*)`），仅放行工作区目录、`/dev/null`
//!   及配置允许的受控临时目录；
//! - 当 `allow_network == false` 时，同时阻断出站网络访问（`(deny network-outbound)`）。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio_util::sync::CancellationToken;

use crate::env::{SandboxEnvPolicy, canonicalize_or_parent, default_denied_read_paths};
use crate::path_guard::WorkspacePathGuard;

/// [`SeatbeltSandbox`] 的可定制策略参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatbeltConfig {
    /// 除工作区与 `/dev/null` 外允许写入的额外目录（默认包含 `/tmp` 等系统临时目录）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区外允许工具只读访问的额外根目录（如会话工具截断输出落盘目录 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内部强制保持只读的子路径（默认保护 `.git` 目录防止子进程篡改 Git 元数据或 hooks）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 禁止重命名/删除/重建的字面量路径（例如开启 `allow_git_write` 时锁定 `.git` 防止 `mv .git` 替换）。
    pub protected_no_unlink_paths: Vec<PathBuf>,
    /// 拒绝子进程读取与写入的宿主机敏感路径（如 `~/.ssh`、`~/.aws`、`~/.medal/auth.json`）。
    pub denied_read_paths: Vec<PathBuf>,
    /// 是否自动附加默认敏感凭据目录拒读清单（默认 `true`）。
    pub deny_default_secret_reads: bool,
    /// 在阻断外网（`allow_network == false`）时是否允许访问本地回环地址 `localhost:*`（默认 `true`）。
    pub allow_loopback: bool,
    /// 子进程环境变量脱敏策略（默认移除常见 API Key 与凭据环境变量）。
    pub env_policy: SandboxEnvPolicy,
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
            extra_writable_paths: paths,
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: vec![PathBuf::from(".git")],
            protected_no_unlink_paths: Vec::new(),
            denied_read_paths: Vec::new(),
            deny_default_secret_reads: true,
            allow_loopback: true,
            env_policy: SandboxEnvPolicy::default(),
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
    /// 构造绑定到指定工作区与配置的 [`SeatbeltSandbox`]。
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: SeatbeltConfig,
    ) -> Result<Self, SandboxError> {
        let guard = WorkspacePathGuard::new(workspace_root)?
            .with_read_only_roots(config.extra_read_only_paths.clone());
        // 尽量规范化额外可写目录（含尚不存在但父目录带软链接如 /var -> /private/var 的路径）
        config.extra_writable_paths = config
            .extra_writable_paths
            .into_iter()
            .map(|p| canonicalize_or_parent(&p))
            .collect();
        // 对相对子路径解析到工作区根下，并通过 canonicalize_or_parent 穿透已存在的软链接父目录（如 .git -> real_git）
        config.protected_read_only_subpaths = config
            .protected_read_only_subpaths
            .into_iter()
            .map(|p| {
                let joined = if p.is_absolute() {
                    p
                } else {
                    guard.canonical_root().join(p)
                };
                canonicalize_or_parent(&joined)
            })
            .collect();
        config.protected_no_unlink_paths = config
            .protected_no_unlink_paths
            .into_iter()
            .map(|p| {
                let joined = if p.is_absolute() {
                    p
                } else {
                    guard.canonical_root().join(p)
                };
                canonicalize_or_parent(&joined)
            })
            .collect();
        // 额外只读根目录（如位于系统临时目录下的 spill_dir）同步加入 OS 级只读保护，
        // 覆盖 extra_writable_paths 中的父级临时目录写权限。
        for ro_root in guard.extra_read_only_roots() {
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }
        // 合并默认与自定义的敏感凭据拒读路径，并排除与工作区重叠的条目避免自锁。
        let canon_ws = guard.canonical_root();
        let mut denied_reads = Vec::new();
        let extra_denied = std::mem::take(&mut config.denied_read_paths);
        let default_denied = if config.deny_default_secret_reads {
            default_denied_read_paths(canon_ws)
        } else {
            Vec::new()
        };
        for raw in default_denied.into_iter().chain(extra_denied) {
            let resolved = canonicalize_or_parent(&raw);
            if resolved.starts_with(canon_ws) || canon_ws.starts_with(&resolved) {
                continue;
            }
            if !denied_reads.contains(&resolved) {
                denied_reads.push(resolved);
            }
        }
        config.denied_read_paths = denied_reads;
        Ok(Self { guard, config })
    }

    /// 返回绑定到当前沙箱的配置只读引用。
    pub const fn config(&self) -> &SeatbeltConfig {
        &self.config
    }
}

/// 纯函数：构造 macOS `sandbox-exec` 使用的 SBPL 策略字符串。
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

/// 纯函数：构造完整 macOS SBPL 策略字符串（额外支持 `protected_no_unlink` 防 `.git` 重命名替换）。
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
    let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    profile.push_str("(allow file-write*\n");
    profile.push_str("    (literal \"/dev/null\")\n");
    let _ = writeln!(
        profile,
        "    (subpath \"{}\")",
        escape_sbpl(&workspace_root.to_string_lossy())
    );
    for path in extra_writable {
        let _ = writeln!(
            profile,
            "    (subpath \"{}\")",
            escape_sbpl(&path.to_string_lossy())
        );
    }
    profile.push_str(")\n");
    // 设计意图：SBPL 中后出现的 rule 优先级高于前序规则，因此在工作区放行之后叠加 deny
    // 即可实现“可写工作区内部对 `.git` 等敏感子目录只读 carve-out”。
    if !protected_read_only.is_empty() || !denied_read_paths.is_empty() {
        profile.push_str("(deny file-write*\n");
        for path in protected_read_only.iter().chain(denied_read_paths.iter()) {
            let _ = writeln!(
                profile,
                "    (subpath \"{}\")",
                escape_sbpl(&path.to_string_lossy())
            );
        }
        profile.push_str(")\n");
    }
    if !protected_no_unlink.is_empty() {
        // 封堵 `allow_git_write = true` 下通过 `mv .git .git_orig && ln -s .evil .git` 替换目录绕过钩子保护
        profile.push_str("(deny file-write-unlink\n");
        for path in protected_no_unlink {
            let _ = writeln!(
                profile,
                "    (literal \"{}\")",
                escape_sbpl(&path.to_string_lossy())
            );
        }
        profile.push_str(")\n");
        profile.push_str("(deny file-write-create\n");
        for path in protected_no_unlink {
            let _ = writeln!(
                profile,
                "    (literal \"{}\")",
                escape_sbpl(&path.to_string_lossy())
            );
        }
        profile.push_str(")\n");
    }
    if !denied_read_paths.is_empty() {
        profile.push_str("(deny file-read*\n");
        for path in denied_read_paths {
            let _ = writeln!(
                profile,
                "    (subpath \"{}\")",
                escape_sbpl(&path.to_string_lossy())
            );
        }
        profile.push_str(")\n");
    }
    if !allow_network {
        profile.push_str("(deny network-outbound)\n");
        profile.push_str("(deny network-inbound)\n");
        profile.push_str("(deny network-bind)\n");
        if allow_loopback {
            // 仅放行本机回环（127.0.0.1 / ::1），外网出站/入站仍保持完全阻断。
            profile.push_str("(allow network-bind (local ip \"localhost:*\"))\n");
            profile.push_str("(allow network-inbound (local ip \"localhost:*\"))\n");
            profile.push_str("(allow network-outbound (remote ip \"localhost:*\"))\n");
        }
    }
    profile
}

fn escape_sbpl(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

#[async_trait]
impl ExecutionSandbox for SeatbeltSandbox {
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        self.guard.validate(path, access)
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

    #[cfg(target_os = "macos")]
    async fn exec_with_io(
        &self,
        mut spec: CommandSpec,
        io: ProcessIoOptions,
        cancel: CancellationToken,
        on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        if io.use_pty
            && let Some((pty_prog, pty_args)) =
                crate::process::wrap_command_in_pty(&spec.program, &spec.args)
        {
            spec.program = pty_prog;
            spec.args = pty_args;
        }
        let cmd = self.build_seatbelt_command(&spec)?;
        crate::process::run_command_with_io(cmd, io, spec.timeout, cancel, on_chunk).await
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

    #[cfg(not(target_os = "macos"))]
    async fn exec_with_io(
        &self,
        _spec: CommandSpec,
        _io: ProcessIoOptions,
        _cancel: CancellationToken,
        _on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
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
        let profile = build_seatbelt_profile_full(
            self.guard.canonical_root(),
            &self.config.extra_writable_paths,
            &self.config.protected_read_only_subpaths,
            &self.config.protected_no_unlink_paths,
            &self.config.denied_read_paths,
            allow_network,
            self.config.allow_loopback,
        );

        let mut cmd = tokio::process::Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p")
            .arg(&profile)
            .arg("--")
            .arg(&spec.program)
            .args(&spec.args)
            .current_dir(safe_cwd);
        crate::env::apply_env_policy_for_network(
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
    #[cfg(target_os = "macos")]
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn builds_valid_sbpl_profile_with_escaping_git_protection_and_network_toggle() {
        let ws = Path::new(r#"/tmp/my "work"\dir"#);
        let extra = vec![PathBuf::from("/private/tmp")];
        let protected = vec![PathBuf::from(r#"/tmp/my "work"\dir/.git"#)];

        let no_net = build_seatbelt_profile(ws, &extra, &protected, false);
        assert!(no_net.contains("(deny file-write*)"));
        assert!(no_net.contains(r#"(literal "/dev/null")"#));
        assert!(no_net.contains(r#"(subpath "/tmp/my \"work\"\\dir")"#));
        assert!(no_net.contains(r#"(subpath "/private/tmp")"#));
        assert!(no_net.contains(r#"(subpath "/tmp/my \"work\"\\dir/.git")"#));

        let allow_pos = no_net.find("(allow file-write*").unwrap();
        let ro_deny_pos = no_net.rfind("(deny file-write*").unwrap();
        assert!(ro_deny_pos > allow_pos);

        assert!(no_net.contains("(deny network-outbound)"));
        assert!(no_net.contains("(deny network-inbound)"));
        assert!(no_net.contains("(deny network-bind)"));

        let with_net = build_seatbelt_profile(ws, &extra, &protected, true);
        assert!(!with_net.contains("(deny network-outbound)"));
        assert!(!with_net.contains("(deny network-inbound)"));
        assert!(!with_net.contains("(deny network-bind)"));
    }

    #[test]
    fn extra_read_only_paths_are_carved_out_in_seatbelt_profile() {
        let ws = tempfile::tempdir().unwrap();
        let spill = tempfile::tempdir().unwrap();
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
            escape_sbpl(&canon_spill.to_string_lossy())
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
        assert!(no_unlink.contains(r#"(literal "/tmp/ws/.git")"#));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "macOS Seatbelt cannot nest inside an outer sandbox"]
    fn live_seatbelt_blocks_writes_outside_workspace() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        // 测试的工作区和外部目录都位于系统临时目录，不能额外放行其共同父目录。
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
        let out = rt
            .block_on(sb.exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "touch inside.txt && touch \"$1/blocked.txt\"".to_owned(),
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
        assert!(ws.path().join("inside.txt").exists(), "{}", out.stderr);
        assert!(!outside.path().join("blocked.txt").exists());
        assert_ne!(out.exit_code, Some(0));
    }
}
