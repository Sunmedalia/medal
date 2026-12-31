//! 轻量无 OS 约束沙箱（[`NoopSandbox`]）：严格检查工作区路径边界，直接执行子进程。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::env::{SandboxEnvPolicy, apply_bypass_env_clear, apply_env_policy_for_network};
use crate::path_guard::WorkspacePathGuard;
use crate::process::{
    ResourceLimits, run_command, run_command_streaming, run_command_with_io, wrap_command_in_pty,
};

/// 保留 [`WorkspacePathGuard`] 路径防逃逸检查（含目录 FD 防 TOCTOU）与子进程超时的轻量级沙箱（不调用 OS 级隔离）。
#[derive(Debug, Clone)]
pub struct NoopSandbox {
    guard: WorkspacePathGuard,
    env_policy: SandboxEnvPolicy,
    resource_limits: ResourceLimits,
    read_only_workspace: bool,
}

impl NoopSandbox {
    /// 构造绑定到指定工作区根目录的 [`NoopSandbox`]。
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self, SandboxError> {
        Ok(Self {
            guard: WorkspacePathGuard::new(workspace_root)?,
            env_policy: SandboxEnvPolicy::default(),
            resource_limits: ResourceLimits::default(),
            read_only_workspace: false,
        })
    }

    /// 构造附带额外只读白名单根目录（如 `spill_dir`）的 [`NoopSandbox`]。
    pub fn with_read_only_roots(
        workspace_root: impl AsRef<Path>,
        roots: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, SandboxError> {
        Ok(Self {
            guard: WorkspacePathGuard::new(workspace_root)?.with_read_only_roots(roots),
            env_policy: SandboxEnvPolicy::default(),
            resource_limits: ResourceLimits::default(),
            read_only_workspace: false,
        })
    }

    /// 配置子进程环境变量脱敏策略。
    #[must_use]
    pub fn with_env_policy(mut self, env_policy: SandboxEnvPolicy) -> Self {
        self.env_policy = env_policy;
        self
    }

    /// 配置子进程资源限额（Unix 上通过零 `unsafe` 的 POSIX `ulimit` 包装施加）。
    #[must_use]
    pub const fn with_resource_limits(mut self, resource_limits: ResourceLimits) -> Self {
        self.resource_limits = resource_limits;
        self
    }

    /// 将工作区标记为只读模式（拒绝写路径校验与 `write_file_atomic`）。
    #[must_use]
    pub const fn with_read_only_workspace(mut self, read_only: bool) -> Self {
        self.read_only_workspace = read_only;
        self
    }

    fn build_command(&self, spec: &CommandSpec) -> Result<Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        if (spec.bypass_sandbox || spec.sandbox_overrides.has_user_overrides())
            && self.read_only_workspace
        {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox escalation is disabled in read-only workspace mode".to_owned(),
            });
        }
        let (program, args) = self.resource_limits.wrap_command(&spec.program, &spec.args);
        let mut cmd = Command::new(&program);
        cmd.args(&args).current_dir(safe_cwd);
        if spec.bypass_sandbox {
            apply_bypass_env_clear(&mut cmd, &self.env_policy, &spec.env);
        } else {
            apply_env_policy_for_network(&mut cmd, &self.env_policy, &spec.env, spec.allow_network);
        }
        Ok(cmd)
    }
}

#[async_trait]
impl ExecutionSandbox for NoopSandbox {
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        if self.read_only_workspace && access == PathAccess::Write {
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
        if self.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox is configured in read-only workspace mode".to_owned(),
            });
        }
        self.guard.write_file_atomic(path, data)
    }

    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_command(&spec)?;
        run_command(cmd, spec.timeout, cancel).await
    }

    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_command(&spec)?;
        run_command_streaming(cmd, spec.timeout, cancel, Some(on_chunk)).await
    }

    async fn exec_with_io(
        &self,
        mut spec: CommandSpec,
        io: ProcessIoOptions,
        cancel: CancellationToken,
        on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        if io.use_pty
            && let Some((pty_prog, pty_args)) = wrap_command_in_pty(&spec.program, &spec.args)
        {
            spec.program = pty_prog;
            spec.args = pty_args;
        }
        let cmd = self.build_command(&spec)?;
        run_command_with_io(cmd, io, spec.timeout, cancel, on_chunk).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read as _;
    use std::time::Duration;

    use tempfile::tempdir;

    use crate::env::apply_env_policy;

    use super::*;

    #[tokio::test]
    async fn executes_captures_output_and_enforces_timeout_and_cancel() {
        let dir = tempdir().unwrap();
        let sb = NoopSandbox::new(dir.path()).unwrap();

        let ok = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "printf 'out'; printf 'err' >&2".to_owned()],
                    cwd: dir.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(ok.exit_code, Some(0));
        assert_eq!(ok.stdout, "out");
        assert_eq!(ok.stderr, "err");
        assert!(!ok.timed_out);

        // 超时强杀慢进程
        let timed = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "sleep 5".to_owned()],
                    cwd: dir.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_millis(80),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(timed.timed_out);
        assert_eq!(timed.exit_code, None);

        // 外部取消信号强杀慢进程
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_clone.cancel();
        });
        let cancelled = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "sleep 5".to_owned()],
                    cwd: dir.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                cancel,
            )
            .await;
        assert!(matches!(cancelled, Err(SandboxError::Cancelled)));
    }

    #[test]
    fn noop_delegates_fd_read_write_and_respects_read_only_workspace() {
        let dir = tempdir().unwrap();
        let sb = NoopSandbox::new(dir.path()).unwrap();
        sb.write_file_atomic(Path::new("a.txt"), b"hello").unwrap();
        let (_, mut f) = sb.open_file_read(Path::new("a.txt")).unwrap();
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");

        let ro = NoopSandbox::new(dir.path())
            .unwrap()
            .with_read_only_workspace(true);
        assert!(ro.open_file_read(Path::new("a.txt")).is_ok());
        assert!(ro.write_file_atomic(Path::new("b.txt"), b"no").is_err());
        assert!(
            ro.validate_path(Path::new("b.txt"), PathAccess::Write)
                .is_err()
        );
    }

    #[tokio::test]
    async fn apply_env_policy_scrubs_preexisting_command_secrets_in_real_subprocess() {
        let dir = tempdir().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s|%s|%s' \"${ANTHROPIC_API_KEY:-}\" \"${GITHUB_TOKEN:-}\" \"${EXPLICIT_KEY:-}\"",
        ])
        .current_dir(dir.path())
        .env("ANTHROPIC_API_KEY", "leaked-secret")
        .env("GITHUB_TOKEN", "kept-by-pass-through");

        let policy = SandboxEnvPolicy {
            scrub_secrets: true,
            pass_through: vec!["GITHUB_TOKEN".to_owned()],
            extra_scrub: Vec::new(),
        };
        let mut explicit = BTreeMap::new();
        explicit.insert("EXPLICIT_KEY".to_owned(), "allowed-explicit".to_owned());
        apply_env_policy(&mut cmd, &policy, &explicit);

        let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, "|kept-by-pass-through|allowed-explicit");
    }
}
