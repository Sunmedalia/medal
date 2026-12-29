//! Linux 原生 Bubblewrap（`bwrap`）OS 级进程沙箱实现（100% 安全 Rust，零 `unsafe`）。
//!
//! # 参考 `openai/codex`（`codex-rs/linux-sandbox`）的设计取舍
//! - **整根只读 + 工作区可写 + 敏感子路径只读叠加**：先用 `--ro-bind / /` 锁死整个宿主
//!   文件系统，再用 `--bind <ws> <ws>` 放开工作区写入，随后对工作区内部的 `.git` 等敏感
//!   目录叠加 `--ro-bind`，防止子进程在可写工作区内篡改 Git hooks 或配置；
//! - **彻底的命名空间隔离**：默认开启 PID 隔离（`--unshare-pid` + `--proc /proc`）、
//!   父进程随葬（`--die-with-parent`）、新会话（`--new-session`），且在 `allow_network == false`
//!   时通过 `--unshare-net` 创建孤立空网络命名空间，从内核层切断一切外连；
//! - **为什么不直接使用 `CommandExt::pre_exec` 调 Landlock/Seccomp**：后者不仅引入 `unsafe`，
//!   还要求严格 async-signal-safe，且 Landlock 无法在已授权可写目录内对 `.git` 单独“挖洞只读”。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, SandboxError};
use tokio_util::sync::CancellationToken;

use crate::path_guard::WorkspacePathGuard;

/// [`BubblewrapSandbox`] 的策略配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BubblewrapConfig {
    /// `bwrap` 可执行文件路径（默认 `"bwrap"`，由 `PATH` 解析或手动指定绝对路径）。
    pub bwrap_path: PathBuf,
    /// 除工作区外额外开放挂载为可写的宿主机目录（默认包含 `/tmp` 等系统临时目录）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区外允许工具只读访问的额外根目录（如会话工具截断输出落盘目录 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内部重新以只读覆盖的敏感子路径（默认保护 `.git`）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 是否隔离 PID 命名空间并挂载独立 `/proc`。
    pub unshare_pid: bool,
    /// 是否随父进程退出自动销毁沙箱子进程树。
    pub die_with_parent: bool,
    /// 是否创建独立终端会话（隔离 TIOCSTI 等终端控制注入）。
    pub new_session: bool,
    /// 若设置为 `Some(bool)`，将强制覆盖单次命令请求的网络开关。
    pub allow_network_override: Option<bool>,
}

impl Default for BubblewrapConfig {
    fn default() -> Self {
        let mut paths = vec![PathBuf::from("/tmp")];
        let env_tmp = std::env::temp_dir();
        if let Ok(canon) = std::fs::canonicalize(&env_tmp) {
            if !paths.contains(&canon) {
                paths.push(canon);
            }
        } else if !paths.contains(&env_tmp) {
            paths.push(env_tmp);
        }
        Self {
            bwrap_path: PathBuf::from("bwrap"),
            extra_writable_paths: paths,
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: vec![PathBuf::from(".git")],
            unshare_pid: true,
            die_with_parent: true,
            new_session: true,
            allow_network_override: None,
        }
    }
}

/// 基于 Linux Bubblewrap（`bwrap`）的进程隔离沙箱（非 Linux 平台调用 `exec` 将返回 `Unsupported`）。
#[derive(Debug, Clone)]
pub struct BubblewrapSandbox {
    guard: WorkspacePathGuard,
    config: BubblewrapConfig,
}

impl BubblewrapSandbox {
    /// 构造绑定到指定工作区与配置的 [`BubblewrapSandbox`]。
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: BubblewrapConfig,
    ) -> Result<Self, SandboxError> {
        let guard = WorkspacePathGuard::new(workspace_root)?
            .with_read_only_roots(config.extra_read_only_paths.clone());
        config.extra_writable_paths = config
            .extra_writable_paths
            .into_iter()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .collect();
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
        // 额外只读根目录（如位于 `/tmp` 下的 spill_dir）同步叠加 `--ro-bind`，
        // 覆盖 `extra_writable_paths` 中的父级临时目录写权限。
        for ro_root in guard.extra_read_only_roots() {
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }
        Ok(Self { guard, config })
    }

    /// 返回绑定到当前沙箱的配置只读引用。
    pub const fn config(&self) -> &BubblewrapConfig {
        &self.config
    }
}

/// 在常见系统路径与 `PATH` 环境变量中探测 `bwrap` 可执行文件。
pub fn find_bwrap_binary() -> Option<PathBuf> {
    for candidate in [Path::new("/usr/bin/bwrap"), Path::new("/bin/bwrap")] {
        if candidate.is_file() {
            return Some(candidate.to_path_buf());
        }
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let full = dir.join("bwrap");
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

/// 纯函数：按安全分层顺序构造传给 `bwrap` 的 CLI 参数列表。
///
/// 设计意图：挂载顺序即安全契约——必须先整根 `--ro-bind / /`，再 `--bind` 工作区，
/// 最后对 `.git` 等敏感子目录叠加 `--ro-bind`，使内层只读保护覆盖外层工作区写权限。
pub fn build_bwrap_args(
    workspace_root: &Path,
    cwd: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    config: &BubblewrapConfig,
    spec: &CommandSpec,
    allow_network: bool,
) -> Vec<OsString> {
    let mut args = Vec::with_capacity(32 + spec.args.len() + spec.env.len() * 3);

    args.extend([
        OsString::from("--ro-bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
    ]);

    if config.unshare_pid {
        args.extend([
            OsString::from("--unshare-pid"),
            OsString::from("--proc"),
            OsString::from("/proc"),
        ]);
    }
    if !allow_network {
        args.push(OsString::from("--unshare-net"));
    }
    if config.die_with_parent {
        args.push(OsString::from("--die-with-parent"));
    }
    if config.new_session {
        args.push(OsString::from("--new-session"));
    }

    args.extend([
        OsString::from("--bind"),
        workspace_root.as_os_str().to_os_string(),
        workspace_root.as_os_str().to_os_string(),
    ]);

    for path in extra_writable {
        let os = path.as_os_str().to_os_string();
        args.extend([OsString::from("--bind"), os.clone(), os]);
    }

    for ro_path in protected_read_only {
        let os = ro_path.as_os_str().to_os_string();
        args.extend([OsString::from("--ro-bind"), os.clone(), os]);
    }

    args.extend([OsString::from("--chdir"), cwd.as_os_str().to_os_string()]);

    for (k, v) in &spec.env {
        args.extend([
            OsString::from("--setenv"),
            OsString::from(k),
            OsString::from(v),
        ]);
    }

    args.push(OsString::from("--"));
    args.push(OsString::from(&spec.program));
    for arg in &spec.args {
        args.push(OsString::from(arg));
    }

    args
}

#[async_trait]
impl ExecutionSandbox for BubblewrapSandbox {
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        self.guard.validate(path, access)
    }

    #[cfg(target_os = "linux")]
    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_bwrap_command(&spec)?;
        crate::process::run_command(cmd, spec.timeout, cancel).await
    }

    #[cfg(target_os = "linux")]
    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_bwrap_command(&spec)?;
        crate::process::run_command_streaming(cmd, spec.timeout, cancel, Some(on_chunk)).await
    }

    #[cfg(not(target_os = "linux"))]
    async fn exec(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "BubblewrapSandbox is only supported on Linux".to_owned(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    async fn exec_streaming(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
        _on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "BubblewrapSandbox is only supported on Linux".to_owned(),
        })
    }
}

#[cfg(target_os = "linux")]
impl BubblewrapSandbox {
    fn build_bwrap_command(
        &self,
        spec: &CommandSpec,
    ) -> Result<tokio::process::Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let allow_network = self
            .config
            .allow_network_override
            .unwrap_or(spec.allow_network);

        // bwrap 要求传入的 --bind / --ro-bind 源路径在宿主机真实存在，预先过滤缺失条目避免误失败
        let existing_extra: Vec<PathBuf> = self
            .config
            .extra_writable_paths
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();
        let existing_protected: Vec<PathBuf> = self
            .config
            .protected_read_only_subpaths
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();

        let args = build_bwrap_args(
            self.guard.canonical_root(),
            &safe_cwd,
            &existing_extra,
            &existing_protected,
            &self.config,
            spec,
            allow_network,
        );

        let mut cmd = tokio::process::Command::new(&self.config.bwrap_path);
        cmd.args(&args);
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    fn find_subsequence(haystack: &[String], needle: &[&str]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
    }

    #[test]
    fn builds_bwrap_args_with_strict_mount_layering_and_network_isolation() {
        let ws = Path::new("/workspace/repo");
        let cwd = Path::new("/workspace/repo/src");
        let extra = vec![PathBuf::from("/tmp")];
        let protected = vec![PathBuf::from("/workspace/repo/.git")];
        let mut env = BTreeMap::new();
        env.insert("FOO".to_owned(), "bar".to_owned());

        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "cargo test".to_owned()],
            cwd: cwd.to_path_buf(),
            env,
            timeout: Duration::from_secs(30),
            allow_network: false,
        };
        let cfg = BubblewrapConfig::default();

        let no_net: Vec<String> = build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, false)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();

        let ro_root_pos = find_subsequence(&no_net, &["--ro-bind", "/", "/"]).unwrap();
        let bind_ws_pos =
            find_subsequence(&no_net, &["--bind", "/workspace/repo", "/workspace/repo"]).unwrap();
        let ro_git_pos = find_subsequence(
            &no_net,
            &["--ro-bind", "/workspace/repo/.git", "/workspace/repo/.git"],
        )
        .unwrap();

        assert!(ro_root_pos < bind_ws_pos);
        assert!(bind_ws_pos < ro_git_pos);
        assert!(no_net.contains(&"--unshare-net".to_owned()));
        assert!(no_net.contains(&"--unshare-pid".to_owned()));
        assert!(no_net.contains(&"--proc".to_owned()));
        assert!(no_net.contains(&"--die-with-parent".to_owned()));
        assert!(no_net.contains(&"--new-session".to_owned()));
        assert!(find_subsequence(&no_net, &["--chdir", "/workspace/repo/src"]).is_some());
        assert!(find_subsequence(&no_net, &["--setenv", "FOO", "bar"]).is_some());
        assert!(find_subsequence(&no_net, &["--", "/bin/sh", "-c", "cargo test"]).is_some());

        let with_net: Vec<String> =
            build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, true)
                .into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
        assert!(!with_net.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn extra_read_only_paths_are_mounted_ro_after_writable_tmp() {
        let ws = tempdir().unwrap();
        let spill = tempdir().unwrap();
        let canon_spill = std::fs::canonicalize(spill.path()).unwrap();

        let sb = BubblewrapSandbox::new(
            ws.path(),
            BubblewrapConfig {
                extra_read_only_paths: vec![spill.path().to_path_buf()],
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();

        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_spill)
        );
        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: sb.guard.canonical_root().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
        };
        let args: Vec<String> = build_bwrap_args(
            sb.guard.canonical_root(),
            sb.guard.canonical_root(),
            &sb.config().extra_writable_paths,
            &sb.config().protected_read_only_subpaths,
            sb.config(),
            &spec,
            false,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

        let spill_str = canon_spill.to_string_lossy().into_owned();
        let ro_spill_pos = find_subsequence(&args, &["--ro-bind", &spill_str, &spill_str]).unwrap();
        let last_rw_bind_pos = args
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] == "--bind")
            .map(|(i, _)| i)
            .max()
            .unwrap();
        assert!(ro_spill_pos > last_rw_bind_pos);
    }

    #[test]
    fn bubblewrap_sandbox_validates_workspace_paths() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join("escape")).unwrap();

        let sb = BubblewrapSandbox::new(ws.path(), BubblewrapConfig::default()).unwrap();
        assert!(
            sb.validate_path(Path::new("nested/new.rs"), PathAccess::Write)
                .is_ok()
        );
        assert!(matches!(
            sb.validate_path(Path::new("../escape.txt"), PathAccess::Read),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            sb.validate_path(Path::new("escape/secret.txt"), PathAccess::Read),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn bubblewrap_exec_returns_unsupported_off_linux() {
        let ws = tempdir().unwrap();
        let sb = BubblewrapSandbox::new(ws.path(), BubblewrapConfig::default()).unwrap();
        let res = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "true".to_owned()],
                    cwd: ws.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(res, Err(SandboxError::Unsupported { .. })));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires bwrap and unprivileged user namespaces"]
    async fn live_bwrap_blocks_outside_writes_and_protects_git() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();

        let mut cfg = BubblewrapConfig {
            extra_writable_paths: vec![],
            ..BubblewrapConfig::default()
        };
        if let Some(bin) = find_bwrap_binary() {
            cfg.bwrap_path = bin;
        }
        let sb = BubblewrapSandbox::new(ws.path(), cfg).unwrap();

        let out = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "touch inside.txt && (touch \"$1/blocked.txt\" || touch .git/hook)"
                            .to_owned(),
                        "sh".to_owned(),
                        outside.path().display().to_string(),
                    ],
                    cwd: ws.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(ws.path().join("inside.txt").exists(), "{}", out.stderr);
        assert!(!outside.path().join("blocked.txt").exists());
        assert!(!ws.path().join(".git/hook").exists());
        assert_ne!(out.exit_code, Some(0));
    }
}
