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
use medal_core::{CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, SandboxError};
use tokio_util::sync::CancellationToken;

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
        // 尽量规范化额外可写目录，避免 `/tmp` -> `/private/tmp` 软链接导致 Seatbelt subpath 不命中
        config.extra_writable_paths = config
            .extra_writable_paths
            .into_iter()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .collect();
        // 对相对子路径解析到工作区根下；若尚不存在也保留完整目标路径以封堵新建篡改
        config.protected_read_only_subpaths = config
            .protected_read_only_subpaths
            .into_iter()
            .map(|p| {
                let joined = if p.is_absolute() {
                    p
                } else {
                    guard.canonical_root().join(p)
                };
                std::fs::canonicalize(&joined).unwrap_or(joined)
            })
            .collect();
        // 额外只读根目录（如位于系统临时目录下的 spill_dir）同步加入 OS 级只读保护，
        // 覆盖 extra_writable_paths 中的父级临时目录写权限。
        for ro_root in guard.extra_read_only_roots() {
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }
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
    if !protected_read_only.is_empty() {
        profile.push_str("(deny file-write*\n");
        for path in protected_read_only {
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
        let profile = build_seatbelt_profile(
            self.guard.canonical_root(),
            &self.config.extra_writable_paths,
            &self.config.protected_read_only_subpaths,
            allow_network,
        );

        let mut cmd = tokio::process::Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p")
            .arg(&profile)
            .arg("--")
            .arg(&spec.program)
            .args(&spec.args)
            .current_dir(safe_cwd)
            .envs(&spec.env);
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
