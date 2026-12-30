//! 轻量无 OS 约束沙箱（[`NoopSandbox`]）：严格检查工作区路径边界，直接执行子进程。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::env::{SandboxEnvPolicy, apply_env_policy};
use crate::path_guard::WorkspacePathGuard;
use crate::process::{
    run_command, run_command_streaming, run_command_with_io, wrap_command_in_pty,
};

/// 保留 [`WorkspacePathGuard`] 路径防逃逸检查与子进程超时的轻量级沙箱（不调用 OS 级隔离）。
#[derive(Debug, Clone)]
pub struct NoopSandbox {
    guard: WorkspacePathGuard,
    env_policy: SandboxEnvPolicy,
}

impl NoopSandbox {
    /// 构造绑定到指定工作区根目录的 [`NoopSandbox`]。
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self, SandboxError> {
        Ok(Self {
            guard: WorkspacePathGuard::new(workspace_root)?,
            env_policy: SandboxEnvPolicy::default(),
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
        })
    }

    /// 配置子进程环境变量脱敏策略。
    #[must_use]
    pub fn with_env_policy(mut self, env_policy: SandboxEnvPolicy) -> Self {
        self.env_policy = env_policy;
        self
    }
}

#[async_trait]
impl ExecutionSandbox for NoopSandbox {
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        self.guard.validate(path, access)
    }

    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).current_dir(safe_cwd);
        apply_env_policy(&mut cmd, &self.env_policy, &spec.env);
        run_command(cmd, spec.timeout, cancel).await
    }

    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).current_dir(safe_cwd);
        apply_env_policy(&mut cmd, &self.env_policy, &spec.env);
        run_command_streaming(cmd, spec.timeout, cancel, Some(on_chunk)).await
    }

    async fn exec_with_io(
        &self,
        spec: CommandSpec,
        io: ProcessIoOptions,
        cancel: CancellationToken,
        on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let mut cmd = if io.use_pty
            && let Some((pty_prog, pty_args)) = wrap_command_in_pty(&spec.program, &spec.args)
        {
            let mut c = Command::new(pty_prog);
            c.args(pty_args);
            c
        } else {
            let mut c = Command::new(&spec.program);
            c.args(&spec.args);
            c
        };
        cmd.current_dir(safe_cwd);
        apply_env_policy(&mut cmd, &self.env_policy, &spec.env);
        run_command_with_io(cmd, io, spec.timeout, cancel, on_chunk).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tempfile::tempdir;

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
                },
                cancel,
            )
            .await;
        assert!(matches!(cancelled, Err(SandboxError::Cancelled)));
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
