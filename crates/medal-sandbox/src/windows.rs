//! Windows 原生沙箱抽象与跨平台 Shell 命令构造器（PowerShell / `cmd.exe` + AppContainer/Job Object 策略描述）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::env::{
    SandboxEnvPolicy, apply_bypass_env_clear, apply_env_policy_for_network,
    default_protected_workspace_subpaths,
};
use crate::path_guard::WorkspacePathGuard;
use crate::process::{
    run_command, run_command_streaming, run_command_with_io, wrap_command_in_pty,
};

/// Windows 平台受支持的原生 Shell 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowsShellKind {
    /// PowerShell 7+ (`pwsh.exe`)，优先选用。
    #[default]
    PowerShellCore,
    /// Windows 内置 PowerShell 5.1 (`powershell.exe`)。
    WindowsPowerShell,
    /// 传统命令提示符 (`cmd.exe`)。
    Cmd,
}

impl WindowsShellKind {
    /// 返回可执行程序名与非交互单条命令执行参数前缀。
    pub const fn program_and_prefix(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::PowerShellCore => ("pwsh", &["-NoProfile", "-NonInteractive", "-Command"]),
            Self::WindowsPowerShell => (
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-Command"],
            ),
            Self::Cmd => ("cmd.exe", &["/D", "/S", "/C"]),
        }
    }
}

/// 将用户 Shell 脚本文本包装为目标 [`WindowsShellKind`] 的 `(program, args)` 调用元组。
pub fn build_windows_shell_invocation(
    shell: WindowsShellKind,
    script: &str,
) -> (String, Vec<String>) {
    let (program, prefix) = shell.program_and_prefix();
    let mut args: Vec<String> = prefix.iter().map(|s| (*s).to_owned()).collect();
    args.push(script.to_owned());
    (program.to_owned(), args)
}

/// Windows 沙箱配置（AppContainer / Restricted Token 与 Job Object 资源配额声明）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsSandboxConfig {
    /// 是否将工作区以只读模式保护（对应 `--sandbox read-only`，禁止一切工作区写入）。
    pub read_only_workspace: bool,
    /// 允许工作区外只读访问的额外根目录（如会话 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内保持只读的受保护子路径（默认 `[".git"]`）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// Job Object 进程内存软限额（字节，默认 4 GiB）。
    pub max_memory_bytes: u64,
    /// Job Object 允许的最大并发子进程数（默认 64）。
    pub max_processes: u32,
    /// 默认 Shell 选型。
    pub default_shell: WindowsShellKind,
    /// 环境变量脱敏策略。
    pub env_policy: SandboxEnvPolicy,
}

impl Default for WindowsSandboxConfig {
    fn default() -> Self {
        Self {
            read_only_workspace: false,
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: default_protected_workspace_subpaths(false),
            max_memory_bytes: 4 * 1024 * 1024 * 1024,
            max_processes: 64,
            default_shell: WindowsShellKind::PowerShellCore,
            env_policy: SandboxEnvPolicy::default(),
        }
    }
}

/// Windows 原生路径护栏与受控子进程沙箱（遵守 `#![forbid(unsafe_code)]`，可在全平台编译测试）。
#[derive(Debug, Clone)]
pub struct WindowsSandbox {
    guard: WorkspacePathGuard,
    config: WindowsSandboxConfig,
}

impl WindowsSandbox {
    /// 创建绑定到指定工作区根目录的 [`WindowsSandbox`]。
    pub fn new(workspace_root: &Path, config: WindowsSandboxConfig) -> Result<Self, SandboxError> {
        let guard = WorkspacePathGuard::new(workspace_root)?
            .with_read_only_roots(config.extra_read_only_paths.clone());
        Ok(Self { guard, config })
    }

    /// 返回当前沙箱配置（含 Job Object 配额与 Shell 选型）。
    pub const fn config(&self) -> &WindowsSandboxConfig {
        &self.config
    }

    fn build_command(&self, spec: &CommandSpec) -> Result<Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        if (spec.bypass_sandbox || spec.sandbox_overrides.has_user_overrides())
            && self.config.read_only_workspace
        {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox escalation is disabled in read-only workspace mode".to_owned(),
            });
        }
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).current_dir(safe_cwd);
        if spec.bypass_sandbox {
            apply_bypass_env_clear(&mut cmd, &self.config.env_policy, &spec.env);
        } else {
            apply_env_policy_for_network(
                &mut cmd,
                &self.config.env_policy,
                &spec.env,
                spec.allow_network,
            );
        }
        Ok(cmd)
    }
}

#[async_trait]
impl ExecutionSandbox for WindowsSandbox {
    /// 当前 Windows 适配器仅提供路径防逃逸护栏与环境变量脱敏，尚未接入 AppContainer/Job Object 进程隔离，
    /// 因此返回 `false`，避免普通 Windows 权限错误被误判为 OS 沙箱拦截。
    fn is_os_sandboxed(&self) -> bool {
        false
    }

    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        if self.config.read_only_workspace && access == PathAccess::Write {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox is configured in read-only workspace mode".to_owned(),
            });
        }
        let resolved = self.guard.validate(path, access)?;
        if access == PathAccess::Write {
            for rel in &self.config.protected_read_only_subpaths {
                let protected = self.guard.canonical_root().join(rel);
                if resolved == protected || resolved.starts_with(&protected) {
                    return Err(SandboxError::PathOutsideWorkspace {
                        path: path.to_path_buf(),
                        workspace_root: self.guard.canonical_root().to_path_buf(),
                    });
                }
            }
        }
        Ok(resolved)
    }

    fn open_file_read(&self, path: &Path) -> Result<(PathBuf, std::fs::File), SandboxError> {
        self.guard.open_file_read(path)
    }

    fn write_file_atomic(&self, path: &Path, data: &[u8]) -> Result<PathBuf, SandboxError> {
        let _ = self.validate_path(path, PathAccess::Write)?;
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
    use super::*;

    #[test]
    fn windows_shell_invocations_and_protected_git_guard_work() {
        let (prog, args) =
            build_windows_shell_invocation(WindowsShellKind::PowerShellCore, "Get-ChildItem");
        assert_eq!(prog, "pwsh");
        assert_eq!(
            args,
            vec!["-NoProfile", "-NonInteractive", "-Command", "Get-ChildItem"]
        );

        let (cmd_prog, cmd_args) = build_windows_shell_invocation(WindowsShellKind::Cmd, "dir");
        assert_eq!(cmd_prog, "cmd.exe");
        assert_eq!(cmd_args, vec!["/D", "/S", "/C", "dir"]);

        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        let sb = WindowsSandbox::new(ws.path(), WindowsSandboxConfig::default()).unwrap();
        assert!(!sb.is_os_sandboxed());
        assert!(
            sb.validate_path(Path::new(".git/config"), PathAccess::Read)
                .is_ok()
        );
        assert!(
            sb.validate_path(Path::new(".git/config"), PathAccess::Write)
                .is_err()
        );

        sb.write_file_atomic(Path::new("win.txt"), b"hello-win")
            .unwrap();
        let (_, mut file) = sb.open_file_read(Path::new("win.txt")).unwrap();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut file, &mut content).unwrap();
        assert_eq!(content, "hello-win");
        assert!(
            sb.write_file_atomic(Path::new(".git/config"), b"no")
                .is_err()
        );

        let ro_sb = WindowsSandbox::new(
            ws.path(),
            WindowsSandboxConfig {
                read_only_workspace: true,
                ..WindowsSandboxConfig::default()
            },
        )
        .unwrap();
        assert!(ro_sb.open_file_read(Path::new("win.txt")).is_ok());
        assert!(ro_sb.write_file_atomic(Path::new("ro.txt"), b"no").is_err());
        assert!(
            ro_sb
                .validate_path(Path::new("ro.txt"), PathAccess::Write)
                .is_err()
        );
    }
}
