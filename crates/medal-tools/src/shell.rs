//! `shell_exec` 工具：通过注入的 [`medal_core::ExecutionSandbox`] 受控执行 Shell 命令。

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use medal_core::{
    CommandSandboxOverrides, CommandSpec, PathAccess, ProgressSender, SandboxRetryProposal,
    ToolContext, ToolError, ToolOutput, TypedTool,
};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::util::map_sandbox_err;

const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 600;
const PIPELINE_TIMEOUT_GRACE_SECS: u64 = 5;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_PREVIEW_LINES: usize = 4;
const MAX_PROGRESS_LINE_BYTES: usize = 240;
const MAX_PARTIAL_BUF_BYTES: usize = 4096;

/// Strongly-typed arguments for `shell_exec`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct ShellExecArgs {
    /// Shell command string executed via `bash -c` (or `/bin/sh -c` fallback) inside the sandbox.
    pub command: String,
    /// Optional working directory inside the workspace (default: ".").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Execution timeout in seconds (default: 60, max: 600).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Allow outbound network access when supported by sandbox policy (default: false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_network: Option<bool>,
    /// Temporarily allow writing `.git` metadata for this command only (hooks/config stay read-only; requires explicit operator approval and is disabled in read-only mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_git_write: Option<bool>,
    /// Temporarily allow writing to additional host directories for this command only while staying inside the OS sandbox (requires explicit operator approval).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_writable_paths: Option<Vec<String>>,
    /// Temporarily exempt specific host paths from the default secret read-deny list for this command only (e.g. `~/.kube`, `~/.docker/config.json`; requires explicit operator approval).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_read_paths: Option<Vec<String>>,
    /// Temporarily allow connecting to specific host Unix domain sockets for this command only while staying inside the OS sandbox (requires explicit operator approval).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_unix_sockets: Option<Vec<String>>,
    /// Request running this single command outside the OS sandbox (default: false; always requires explicit operator approval and is disabled in read-only mode). Use only when fine-grained overrides are insufficient (e.g. Docker + Keychain/SSH agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass_sandbox: Option<bool>,
    /// Concise reason shown to the operator when requesting `bypass_sandbox: true`, `allow_network: true`, or fine-grained sandbox overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justification: Option<String>,
}

/// 串行沙箱 Shell 执行工具（`shell_exec`）。
///
/// 设计意图：不直接调用 `std::process::Command`，而是全部委托给 `ctx.sandbox.exec`，
/// 从而确保在任意部署环境中自动继承工作区隔离与 OS 沙箱边界。
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellExecTool;

/// 返回当前平台优先使用的 Shell 路径（Unix 优先 `/bin/bash`，缺失时回退 `/bin/sh`）。
pub fn preferred_shell() -> &'static str {
    if Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else {
        "/bin/sh"
    }
}

/// 注入非交互式默认环境变量（仅当宿主环境与目标 `env` 中均未设置时写入），
/// 防止 `git`、`less`、`pip` 等命令因等待 TTY 交互输入而挂起。
pub(crate) fn apply_non_interactive_env_defaults(env: &mut BTreeMap<String, String>) {
    apply_non_interactive_env_defaults_with(env, |key| std::env::var_os(key).is_some());
}

fn apply_non_interactive_env_defaults_with(
    env: &mut BTreeMap<String, String>,
    is_set_in_host: impl Fn(&str) -> bool,
) {
    const DEFAULTS: [(&str, &str); 4] = [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("PAGER", "cat"),
        ("GIT_PAGER", "cat"),
        ("PIP_NO_INPUT", "1"),
    ];
    for (key, value) in DEFAULTS {
        if !is_set_in_host(key) {
            env.entry(key.to_owned())
                .or_insert_with(|| value.to_owned());
        }
    }
}

#[async_trait]
impl TypedTool for ShellExecTool {
    type Args = ShellExecArgs;

    fn name(&self) -> &'static str {
        "shell_exec"
    }

    fn description(&self) -> &'static str {
        "Execute a shell command inside the workspace OS sandbox with timeout, non-interactive environment defaults, and output capture. By default, outbound network, host Unix sockets (e.g. Docker), host credentials (~/.ssh, ~/.kube, ~/.docker/config.json, Keychain), and writes outside the workspace or to .git/.medal are blocked. Prefer minimal per-command escalations (allow_network=true, allow_git_write=true, extra_writable_paths, allow_read_paths, allow_unix_sockets) over bypass_sandbox=true when staying inside the OS sandbox is possible; all escalations require explicit operator approval. Prefer list_dir, glob, grep, read_file, edit_file, and multi_edit for file inspection and editing."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::ProcessExec
    }

    fn max_timeout(&self) -> Option<Duration> {
        // 允许单次命令最高运行至 MAX_TIMEOUT_SECS（600s），避免被运行时默认 120s 管线看门狗提前掐断
        Some(Duration::from_secs(
            MAX_TIMEOUT_SECS + PIPELINE_TIMEOUT_GRACE_SECS,
        ))
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        if args.command.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "command must not be empty".to_owned(),
            });
        }

        let cwd_input = args.cwd.as_deref().unwrap_or(".");
        // 使用 PathAccess::Write 强制 cwd 必须位于工作区根内（绝不允许切到 spill_dir 等工作区外只读根目录）
        let safe_cwd = ctx
            .sandbox
            .validate_path(Path::new(cwd_input), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let secs = args
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let timeout = Duration::from_secs(secs);

        let forwarder = Arc::new(ShellProgressForwarder::new(
            ctx.progress.clone(),
            PROGRESS_EMIT_INTERVAL,
        ));
        let on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync> = {
            let forwarder = Arc::clone(&forwarder);
            Arc::new(move |is_stderr, chunk| forwarder.push_chunk(is_stderr, chunk))
        };
        // 尾沿刷新看门狗：使用 RAII AbortOnDrop 守护，即使外层 Future 被取消 drop 也必定终止任务并释放通道
        let _flusher = AbortOnDrop({
            let forwarder = Arc::clone(&forwarder);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(PROGRESS_EMIT_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    forwarder.flush(forwarder.interval);
                }
            })
        });

        let mut env = BTreeMap::new();
        apply_non_interactive_env_defaults(&mut env);
        let bypass_sandbox = args.bypass_sandbox.unwrap_or(false);
        let allow_network = bypass_sandbox || args.allow_network.unwrap_or(false);
        let sandbox_overrides = build_command_sandbox_overrides(&args);
        let raw_command = args.command.clone();
        let is_os_sandboxed = ctx.sandbox.is_os_sandboxed();

        let output = ctx
            .sandbox
            .exec_streaming(
                CommandSpec {
                    program: preferred_shell().to_owned(),
                    args: vec!["-c".to_owned(), raw_command.clone()],
                    cwd: safe_cwd,
                    env,
                    timeout,
                    allow_network,
                    bypass_sandbox,
                    sandbox_overrides,
                },
                ctx.cancel,
                on_chunk,
            )
            .await
            .map_err(|err| map_sandbox_err(&err))?;

        // A fast command can finish before the throttle timer sees the final chunks.
        // Only publish a pending preview, never repeat one already sent by the timer.
        forwarder.flush(Duration::ZERO);
        if output.timed_out {
            // 超时后保留已捕获的部分 stdout/stderr 反馈给模型，帮助定位卡死点
            return Ok(ToolOutput::error(format_timeout_output(
                timeout,
                &output.stdout,
                &output.stderr,
            )));
        }

        let mut formatted = format_command_output(output.exit_code, &output.stdout, &output.stderr);
        if output.exit_code == Some(0) {
            Ok(ToolOutput::text(formatted))
        } else {
            let mut retry_proposal = None;
            // 当命令在 OS 沙箱内失败且命中典型沙箱拦截特征时，追加结构化诊断提示并生成原地最小权限重试建议
            if is_os_sandboxed
                && !bypass_sandbox
                && let Some(diag) =
                    diagnose_sandbox_denial(&args, &output.stdout, &output.stderr, allow_network)
            {
                let _ = write!(formatted, "\n--- sandbox_hint ---\n{}", diag.hint);
                retry_proposal = diag.retry_proposal;
            }
            // 非零退出码属于模型可感知/可自纠错的失败输出，保留完整 stdout/stderr
            let mut tool_out = ToolOutput::error(formatted);
            if let Some(proposal) = retry_proposal {
                tool_out = tool_out.with_sandbox_retry(proposal);
            }
            Ok(tool_out)
        }
    }
}

struct SandboxDenialDiagnosis {
    hint: &'static str,
    retry_proposal: Option<SandboxRetryProposal>,
}

fn build_command_sandbox_overrides(args: &ShellExecArgs) -> CommandSandboxOverrides {
    CommandSandboxOverrides {
        extra_writable_paths: args
            .extra_writable_paths
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        allow_read_paths: args
            .allow_read_paths
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        allow_unix_sockets: args
            .allow_unix_sockets
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        allow_git_write: args.allow_git_write.unwrap_or(false),
        local_proxy_port: None,
    }
}

fn build_retry_proposal(
    patched: &ShellExecArgs,
    reason: String,
    is_bypass_sandbox: bool,
) -> Option<SandboxRetryProposal> {
    serde_json::to_value(patched)
        .ok()
        .map(|patched_input| SandboxRetryProposal {
            reason,
            patched_input,
            is_bypass_sandbox,
        })
}

fn extract_standalone_credential_path(combined: &str) -> Option<&'static str> {
    for (needle, path) in [
        (".docker/config.json", "~/.docker/config.json"),
        (".config/gh", "~/.config/gh"),
        (".kube", "~/.kube"),
        (".aws", "~/.aws"),
        (".npmrc", "~/.npmrc"),
        (".pypirc", "~/.pypirc"),
    ] {
        if combined.contains(needle) {
            return Some(path);
        }
    }
    None
}

fn extract_dial_unix_socket_path(raw: &str) -> Option<String> {
    let idx = raw.to_ascii_lowercase().find("dial unix ")?;
    let rest = &raw[idx + "dial unix ".len()..];
    let token = rest
        .split(|c: char| c.is_whitespace() || matches!(c, ':' | '\'' | '"' | ',' | ';' | ')' | ']'))
        .next()?
        .trim();
    if token.starts_with('/')
        && token.len() > 1
        && !Path::new(token)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        Some(token.to_owned())
    } else {
        None
    }
}

/// 引号感知检测 Shell 命令是否包含链式/复合操作符或命令替换（避免原地重试对前置命令重复产生副作用）。
fn is_compound_shell_command(command: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = command.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if matches!(b, b';' | b'|' | b'&' | b'\n' | b'\r' | b'`') {
                return true;
            }
            if b == b'$' && bytes.get(i + 1) == Some(&b'(') {
                return true;
            }
        } else if in_double && (b == b'`' || (b == b'$' && bytes.get(i + 1) == Some(&b'('))) {
            return true;
        }
        i += 1;
    }
    false
}

/// 按词边界识别首个可执行命令是否为典型联网工具（避免 `hugo ` 误匹配 `"go "`）。
fn command_uses_network_tool(command: &str) -> bool {
    let mut tokens = command.split_whitespace();
    let Some(first) = tokens.next() else {
        return false;
    };
    let bin = Path::new(first)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(first)
        .to_ascii_lowercase();
    if matches!(
        bin.as_str(),
        "curl" | "wget" | "npm" | "pnpm" | "yarn" | "pip" | "pip3" | "uv" | "cargo" | "go" | "brew"
    ) {
        return true;
    }
    if bin == "git"
        && let Some(sub) = tokens.next()
    {
        return matches!(
            sub.to_ascii_lowercase().as_str(),
            "fetch" | "pull" | "push" | "clone" | "ls-remote"
        );
    }
    false
}

#[allow(clippy::too_many_lines)]
fn diagnose_sandbox_denial(
    args: &ShellExecArgs,
    _stdout: &str,
    stderr: &str,
    allow_network: bool,
) -> Option<SandboxDenialDiagnosis> {
    // 仅基于 stderr 判断沙箱拦截特征，防止脚本/测试在 stdout 打印伪造错误信息诱发沙箱提权重试。
    let combined = stderr.to_ascii_lowercase();
    if combined.trim().is_empty() {
        return None;
    }
    // 复合/链式命令禁止自动原地重跑（避免前置步骤重复产生副作用），仅保留诊断 hint 供模型拆分重试。
    let allow_auto_retry = !is_compound_shell_command(&args.command);

    // 1. 宿主机容器/守护进程 Unix Socket 拦截（docker / podman / containerd / local DB socket）
    let is_container_daemon = combined.contains("docker.sock")
        || combined.contains("podman.sock")
        || combined.contains("containerd.sock")
        || combined.contains("cannot connect to the docker daemon")
        || combined.contains("is the docker daemon running");
    let is_generic_unix_dial = combined.contains("dial unix")
        && (combined.contains("operation not permitted")
            || combined.contains("permission denied")
            || combined.contains("no such file or directory")
            || combined.contains("not a socket"));
    if is_container_daemon || is_generic_unix_dial {
        let retry_proposal = if allow_auto_retry {
            let mut patched = args.clone();
            let (reason, is_bypass) = if !is_container_daemon
                && let Some(sock_path) = extract_dial_unix_socket_path(stderr)
                && !patched
                    .allow_unix_sockets
                    .as_ref()
                    .is_some_and(|list| list.contains(&sock_path))
            {
                patched
                    .allow_unix_sockets
                    .get_or_insert_with(Vec::new)
                    .push(sock_path.clone());
                (
                    format!("allow host Unix socket '{sock_path}' inside OS sandbox and retry"),
                    false,
                )
            } else {
                patched.bypass_sandbox = Some(true);
                patched.justification = Some(
                    "Command needs host daemon Unix socket (e.g. Docker/Podman) blocked by OS sandbox"
                        .to_owned(),
                );
                (
                    "host daemon Unix socket blocked by OS sandbox; retry outside sandbox"
                        .to_owned(),
                    true,
                )
            };
            build_retry_proposal(&patched, reason, is_bypass)
        } else {
            None
        };
        return Some(SandboxDenialDiagnosis {
            hint: "Command appears blocked from connecting to a host Unix daemon socket (e.g. Docker/Podman). Host sockets and ~/.docker/config.json are blocked inside the OS sandbox. Retry with allow_unix_sockets or bypass_sandbox=true and a concise justification (requires operator approval), or ask the operator to allow the socket via `/sandbox allow-socket <path>`.",
            retry_proposal,
        });
    }

    // 2. 无外网模式下的典型 DNS / 建连失败 → 最小权限原地升级：仅开启 allow_network=true（仍在 OS 沙箱内）
    if !allow_network {
        let net_err = combined.contains("could not resolve host")
            || combined.contains("temporary failure in name resolution")
            || combined.contains("nodename nor servname provided")
            || combined.contains("name or service not known")
            || combined.contains("network is unreachable")
            || combined.contains("no route to host")
            || combined.contains("failed to lookup address information")
            || combined.contains("eai_again")
            || combined.contains("enotfound")
            || (combined.contains("operation not permitted")
                && command_uses_network_tool(&args.command));
        if net_err {
            let retry_proposal = if allow_auto_retry {
                let mut patched = args.clone();
                patched.allow_network = Some(true);
                build_retry_proposal(
                    &patched,
                    "outbound network blocked by OS sandbox; retry with allow_network=true inside sandbox"
                        .to_owned(),
                    false,
                )
            } else {
                None
            };
            return Some(SandboxDenialDiagnosis {
                hint: "Outbound network access is disabled by default in the OS sandbox (allow_network=false). Retry with allow_network=true if internet access is sufficient, or bypass_sandbox=true with a justification if host proxies, credentials, or daemons are also required.",
                retry_proposal,
            });
        }
    }

    // 3. `.git` 只读写保护拦截 → 最小权限原地升级：仅放宽 allow_git_write=true（hooks/config 仍锁死）；
    // 若已开启 allow_git_write 仍被拦（通常命中 hooks/config 保护），绝不自动提议 bypass_sandbox=true。
    if combined.contains(".git")
        && (combined.contains("operation not permitted")
            || combined.contains("read-only file system")
            || combined.contains("permission denied")
            || combined.contains("unable to create"))
    {
        let retry_proposal = if allow_auto_retry && args.allow_git_write != Some(true) {
            let mut patched = args.clone();
            patched.allow_git_write = Some(true);
            build_retry_proposal(
                &patched,
                "writing .git metadata blocked; retry with allow_git_write=true (hooks/config remain locked)"
                    .to_owned(),
                false,
            )
        } else {
            None
        };
        return Some(SandboxDenialDiagnosis {
            hint: "Writing to `.git` is blocked by default in the OS sandbox. Retry with allow_git_write=true (keeps hooks/config locked), ask the operator to enable `/sandbox git-write on`, or retry with bypass_sandbox=true and a concise justification.",
            retry_proposal,
        });
    }

    // 4. 宿主机敏感凭据 / SSH / Keychain 拦截 → 优先最小权限 allow_read_paths，否则脱沙箱
    let needs_keychain_or_agent = combined.contains("permission denied (publickey)")
        || combined.contains("docker-credential-osxkeychain")
        || combined.contains("errsec")
        || combined.contains("keychain")
        || combined.contains(".ssh");
    let cred_blocked = combined.contains("permission denied (publickey)")
        || combined.contains("docker-credential-osxkeychain")
        || combined.contains("errsec")
        || ((combined.contains(".ssh")
            || combined.contains(".aws")
            || combined.contains(".kube")
            || combined.contains(".config/gh")
            || combined.contains(".docker/config.json")
            || combined.contains(".npmrc")
            || combined.contains(".pypirc")
            || combined.contains("keychain"))
            && (combined.contains("operation not permitted")
                || combined.contains("permission denied")
                || combined.contains("no such file or directory")
                || combined.contains("cannot open")
                || combined.contains("failed")));
    if cred_blocked {
        let retry_proposal = if allow_auto_retry {
            let mut patched = args.clone();
            let (reason, is_bypass) = if !needs_keychain_or_agent
                && let Some(cred_path) = extract_standalone_credential_path(&combined)
                && !patched
                    .allow_read_paths
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|p| p == cred_path))
            {
                patched
                    .allow_read_paths
                    .get_or_insert_with(Vec::new)
                    .push(cred_path.to_owned());
                (
                    format!(
                        "credential path '{cred_path}' blocked; retry with read-only exemption inside sandbox"
                    ),
                    false,
                )
            } else {
                patched.bypass_sandbox = Some(true);
                patched.justification = Some(
                    "Command needs host credentials/SSH agent/Keychain protected by OS sandbox"
                        .to_owned(),
                );
                (
                    "host credentials/SSH/Keychain blocked by OS sandbox; retry outside sandbox"
                        .to_owned(),
                    true,
                )
            };
            build_retry_proposal(&patched, reason, is_bypass)
        } else {
            None
        };
        return Some(SandboxDenialDiagnosis {
            hint: "Host credentials (~/.ssh, ~/.aws, ~/.kube, ~/.docker/config.json, ~/.config/gh, Keychains, and SSH_AUTH_SOCK) are protected inside the OS sandbox. Retry with allow_read_paths or bypass_sandbox=true and a concise justification (requires operator approval), or ask the operator to allow read access via `/sandbox allow-read <path>`.",
            retry_proposal,
        });
    }

    // 5. 通用 OS 沙箱权限/只读拦截：仅返回诊断 hint，不盲目提议全脱沙箱重跑（防止误越过 `.medal` 等保护）
    if combined.contains("operation not permitted") || combined.contains("read-only file system") {
        return Some(SandboxDenialDiagnosis {
            hint: "Command failed with an OS permission error that may be caused by the workspace sandbox (writes outside the workspace, host sockets, and Mach/IPC services are restricted). Retry with extra_writable_paths or bypass_sandbox=true and a concise justification if host access is genuinely required, or ask the operator to allow a path via `/sandbox allow-write <path>`.",
            retry_proposal: None,
        });
    }

    None
}

/// 启发式识别 OS 沙箱内命令失败是否疑似由沙箱限制引起，返回供模型自纠错的结构化建议。
#[cfg(test)]
pub(crate) fn detect_sandbox_denial_hint(
    command: &str,
    stdout: &str,
    stderr: &str,
    allow_network: bool,
) -> Option<&'static str> {
    let args = ShellExecArgs {
        command: command.to_owned(),
        cwd: None,
        timeout_secs: None,
        allow_network: Some(allow_network),
        allow_git_write: None,
        extra_writable_paths: None,
        allow_read_paths: None,
        allow_unix_sockets: None,
        bypass_sandbox: None,
        justification: None,
    };
    diagnose_sandbox_denial(&args, stdout, stderr, allow_network).map(|d| d.hint)
}

fn format_timeout_output(timeout: Duration, stdout: &str, stderr: &str) -> String {
    let mut out = format!("command timed out after {}s\n", timeout.as_secs());
    if !stdout.is_empty() {
        let _ = writeln!(out, "--- stdout (partial) ---\n{}", stdout.trim_end());
    }
    if !stderr.is_empty() {
        let _ = writeln!(out, "--- stderr (partial) ---\n{}", stderr.trim_end());
    }
    out.trim_end().to_owned()
}

fn format_command_output(exit_code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let mut out = String::new();
    match exit_code {
        Some(code) => {
            let _ = writeln!(out, "exit_code: {code}");
        }
        None => {
            let _ = writeln!(out, "exit_code: <terminated by signal>");
        }
    }
    if !stdout.is_empty() {
        let _ = writeln!(out, "--- stdout ---\n{}", stdout.trim_end());
    }
    if !stderr.is_empty() {
        let _ = writeln!(out, "--- stderr ---\n{}", stderr.trim_end());
    }
    out.trim_end().to_owned()
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Default)]
struct ShellProgressState {
    stdout_buf: String,
    stderr_buf: String,
    recent_lines: VecDeque<String>,
    last_was_cr_overwrite: bool,
    dirty: bool,
    last_emit: Option<Instant>,
}

impl ShellProgressState {
    fn record_line(&mut self, line: String, is_cr_overwrite: bool) {
        if self.last_was_cr_overwrite && !self.recent_lines.is_empty() {
            let _ = self.recent_lines.pop_back();
        }
        self.recent_lines.push_back(line);
        while self.recent_lines.len() > PROGRESS_PREVIEW_LINES {
            let _ = self.recent_lines.pop_front();
        }
        self.last_was_cr_overwrite = is_cr_overwrite;
        self.dirty = true;
    }

    fn take_preview_if_due(&mut self, now: Instant, interval: Duration) -> Option<String> {
        if !self.dirty || self.recent_lines.is_empty() {
            return None;
        }
        let due = self
            .last_emit
            .is_none_or(|prev| now.saturating_duration_since(prev) >= interval);
        if !due {
            return None;
        }
        self.dirty = false;
        self.last_emit = Some(now);
        Some(
            self.recent_lines
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

/// 将 `shell_exec` 实时流式输出清洗为多行滚动预览并节流转发到 [`ProgressSender`]。
struct ShellProgressForwarder {
    progress: ProgressSender,
    interval: Duration,
    state: Mutex<ShellProgressState>,
}

impl ShellProgressForwarder {
    fn new(progress: ProgressSender, interval: Duration) -> Self {
        Self {
            progress,
            interval,
            state: Mutex::new(ShellProgressState::default()),
        }
    }

    fn push_chunk(&self, is_stderr: bool, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let buf = if is_stderr {
            &mut st.stderr_buf
        } else {
            &mut st.stdout_buf
        };
        for (line, is_cr) in extract_progress_updates(buf, chunk) {
            st.record_line(line, is_cr);
        }
        self.emit_pending(&mut st, self.interval);
    }

    fn flush(&self, interval: Duration) {
        if let Ok(mut st) = self.state.lock() {
            self.emit_pending(&mut st, interval);
        }
    }

    // ProgressSender uses try_send. Serialize selection and delivery so a timer
    // cannot publish an older preview after the command's final flush.
    fn emit_pending(&self, st: &mut ShellProgressState, interval: Duration) {
        if let Some(preview) = st.take_preview_if_due(Instant::now(), interval) {
            self.progress.emit(preview);
        }
    }
}

/// 从增量输出中提取所有清洗后的非空进度行（以及末尾 `\r` 覆盖型进度条），
/// 返回 `(cleaned_line, is_cr_overwrite)` 列表。
///
/// 仅逆序扫描末尾至多 `PROGRESS_PREVIEW_LINES + 1` 条非空行，将高频刷屏块的清洗开销从 O(lines) 降为 O(1)。
fn extract_progress_updates(buf: &mut String, chunk: &str) -> Vec<(String, bool)> {
    buf.push_str(chunk);
    let max_keep = PROGRESS_PREVIEW_LINES + 1;
    let mut updates = Vec::with_capacity(max_keep);

    if let Some(last_nl) = buf.rfind('\n') {
        let after_nl = &buf[last_nl + 1..];
        let (cr_tail, drain_to) = if let Some(cr_pos) = after_nl.rfind('\r') {
            (
                sanitize_progress_line(&after_nl[..cr_pos]),
                last_nl + 1 + cr_pos,
            )
        } else {
            (None, last_nl)
        };

        let need = max_keep.saturating_sub(usize::from(cr_tail.is_some()));
        for raw_line in buf[..last_nl].rsplit('\n') {
            if updates.len() >= need {
                break;
            }
            if let Some(cleaned) = sanitize_progress_line(raw_line) {
                updates.push((cleaned, false));
            }
        }
        updates.reverse();
        if let Some(cleaned_cr) = cr_tail {
            updates.push((cleaned_cr, true));
        }
        buf.drain(..=drain_to);
    } else if let Some(cr_pos) = buf.rfind('\r') {
        if let Some(cleaned) = sanitize_progress_line(&buf[..cr_pos]) {
            updates.push((cleaned, true));
        }
        buf.drain(..=cr_pos);
    }

    if buf.len() > MAX_PARTIAL_BUF_BYTES {
        let mut cut = buf.len().saturating_sub(MAX_PARTIAL_BUF_BYTES);
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }

    updates
}

fn sanitize_progress_line(raw: &str) -> Option<String> {
    // 先剥离 ANSI 转义序列再选取最后一个非空 `\r` 覆写片段，防止 `\r\x1b[K` 丢弃前段正文
    raw.rsplit('\r').find_map(strip_ansi_progress_segment)
}

fn strip_ansi_progress_segment(segment: &str) -> Option<String> {
    let ellipsis_bytes = '…'.len_utf8();
    let mut cleaned = String::with_capacity(segment.len().min(MAX_PROGRESS_LINE_BYTES));
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            if c == '\x1b' {
                                let _ = chars.next();
                            }
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    let _ = chars.next();
                    let _ = chars.next();
                }
                Some('0'..='~') => {
                    let _ = chars.next();
                }
                _ => {}
            }
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            if ch == '\t' {
                cleaned.push(' ');
            }
            continue;
        }
        if cleaned.len() + ch.len_utf8() + ellipsis_bytes > MAX_PROGRESS_LINE_BYTES {
            cleaned.push('…');
            break;
        }
        cleaned.push(ch);
    }
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    #[test]
    fn non_interactive_env_defaults_respect_existing_and_host_values_without_ci() {
        let mut env = BTreeMap::new();
        env.insert("PAGER".to_owned(), "less -R".to_owned());
        apply_non_interactive_env_defaults_with(&mut env, |key| key == "GIT_PAGER");

        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(env.get("PAGER").map(String::as_str), Some("less -R"));
        assert!(!env.contains_key("GIT_PAGER"));
        assert_eq!(env.get("PIP_NO_INPUT").map(String::as_str), Some("1"));
        assert!(!env.contains_key("CI"));
    }

    #[test]
    fn final_flush_emits_throttled_lines_once() {
        let (tx, mut rx) = mpsc::channel(4);
        let forwarder =
            ShellProgressForwarder::new(ProgressSender::new(tx), Duration::from_secs(60));
        forwarder.push_chunk(false, "first\n");
        forwarder.push_chunk(true, "second\n");
        forwarder.push_chunk(false, "third\n");
        assert_eq!(rx.try_recv().unwrap(), "first");
        assert!(rx.is_empty());
        forwarder.flush(Duration::ZERO);
        forwarder.flush(Duration::ZERO);
        assert_eq!(rx.try_recv().unwrap(), "first\nsecond\nthird");
        assert!(rx.is_empty());
    }

    #[test]
    fn progress_forwarder_emits_multiline_rolling_preview_handles_cr_ansi_and_throttles() {
        let (tx, mut rx) = mpsc::channel(16);
        let forwarder =
            ShellProgressForwarder::new(ProgressSender::new(tx), Duration::from_millis(20));

        // 首块多行立即可见（多行滚动预览）
        forwarder.push_chunk(false, "step 1\nstep 2\n");
        assert_eq!(rx.try_recv().ok().as_deref(), Some("step 1\nstep 2"));

        // 节流窗口内连续刷屏不会泛洪通道，但会保留最后 4 行滚动窗口
        for i in 0..50 {
            forwarder.push_chunk(false, &format!("flood {i}\n"));
        }
        assert!(rx.try_recv().is_err());

        // 尾沿刷新在窗口到期后补发最近 4 行滚动预览
        std::thread::sleep(Duration::from_millis(25));
        forwarder.flush(forwarder.interval);
        assert_eq!(
            rx.try_recv().ok().as_deref(),
            Some("flood 46\nflood 47\nflood 48\nflood 49")
        );

        // `\r` 进度条覆盖末行而不刷满整个预览窗口
        std::thread::sleep(Duration::from_millis(25));
        forwarder.push_chunk(false, "Downloading 45%\r");
        assert_eq!(
            rx.try_recv().ok().as_deref(),
            Some("flood 47\nflood 48\nflood 49\nDownloading 45%")
        );
        std::thread::sleep(Duration::from_millis(25));
        forwarder.push_chunk(false, "Downloading 90%\r");
        assert_eq!(
            rx.try_recv().ok().as_deref(),
            Some("flood 47\nflood 48\nflood 49\nDownloading 90%")
        );

        // `\r\x1b[K` 与非 CSI ESC 序列（如 `\x1b(B`）清洗准确且长度严格不超上限
        assert_eq!(
            sanitize_progress_line("10%\r50%\r\x1b[32m100% done\x1b[0m\r\x1b[K"),
            Some("100% done".to_owned())
        );
        assert_eq!(
            sanitize_progress_line("\x1b(B\x1b[mDone"),
            Some("Done".to_owned())
        );
        let long = "a".repeat(500);
        let truncated = sanitize_progress_line(&long).unwrap();
        assert!(truncated.len() <= MAX_PROGRESS_LINE_BYTES);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn detect_sandbox_denial_hint_classifies_common_restrictions_without_false_positives() {
        let docker_hint = detect_sandbox_denial_hint(
            "docker pull alpine:3.20",
            "",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
            false,
        )
        .expect("expected docker socket hint");
        assert!(docker_hint.contains("bypass_sandbox=true"));
        assert!(docker_hint.contains("/sandbox allow-socket"));

        let net_hint = detect_sandbox_denial_hint(
            "curl https://crates.io",
            "",
            "curl: (6) Could not resolve host: crates.io",
            false,
        )
        .expect("expected network hint");
        assert!(net_hint.contains("allow_network=true"));

        // allow_network=true 时不应再误提示开启 allow_network
        assert!(
            detect_sandbox_denial_hint(
                "curl https://nonexistent.invalid",
                "",
                "curl: (6) Could not resolve host: nonexistent.invalid",
                true,
            )
            .is_none()
        );

        let git_hint = detect_sandbox_denial_hint(
            "git commit -m test",
            "",
            "fatal: Unable to create '/repo/.git/index.lock': Operation not permitted",
            false,
        )
        .expect("expected git-write hint");
        assert!(git_hint.contains("/sandbox git-write on"));

        let cred_hint = detect_sandbox_denial_hint(
            "git push origin main",
            "",
            "git@github.com: Permission denied (publickey).",
            true,
        )
        .expect("expected credentials hint");
        assert!(cred_hint.contains("/sandbox allow-read"));

        // 普通编译或单测失败不应产生误报提示
        assert!(
            detect_sandbox_denial_hint(
                "cargo test",
                "",
                "error[E0308]: mismatched types\n  --> src/lib.rs:10:5",
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn diagnose_sandbox_denial_proposes_minimal_privilege_retries() {
        // 结构化最小权限重试建议：网络/git/独立凭据/非容器 socket 均优先停留在 OS 沙箱内
        let mk_args = |cmd: &str| ShellExecArgs {
            command: cmd.to_owned(),
            cwd: None,
            timeout_secs: None,
            allow_network: None,
            allow_git_write: None,
            extra_writable_paths: None,
            allow_read_paths: None,
            allow_unix_sockets: None,
            bypass_sandbox: None,
            justification: None,
        };

        let net_diag = diagnose_sandbox_denial(
            &mk_args("curl https://crates.io"),
            "",
            "curl: (6) Could not resolve host: crates.io",
            false,
        )
        .unwrap();
        let net_prop = net_diag.retry_proposal.unwrap();
        assert!(!net_prop.is_bypass_sandbox);
        assert_eq!(net_prop.patched_input["allow_network"], true);
        assert!(net_prop.patched_input.get("bypass_sandbox").is_none());

        let git_diag = diagnose_sandbox_denial(
            &mk_args("git commit -m test"),
            "",
            "fatal: Unable to create '/repo/.git/index.lock': Operation not permitted",
            false,
        )
        .unwrap();
        let git_prop = git_diag.retry_proposal.unwrap();
        assert!(!git_prop.is_bypass_sandbox);
        assert_eq!(git_prop.patched_input["allow_git_write"], true);

        let kube_diag = diagnose_sandbox_denial(
            &mk_args("kubectl get pods"),
            "",
            "error: open /Users/alice/.kube/config: operation not permitted",
            true,
        )
        .unwrap();
        let kube_prop = kube_diag.retry_proposal.unwrap();
        assert!(!kube_prop.is_bypass_sandbox);
        assert_eq!(
            kube_prop.patched_input["allow_read_paths"],
            serde_json::json!(["~/.kube"])
        );

        let pg_diag = diagnose_sandbox_denial(
            &mk_args("psql"),
            "",
            "dial unix /tmp/.s.PGSQL.5432: connect: operation not permitted",
            false,
        )
        .unwrap();
        let pg_prop = pg_diag.retry_proposal.unwrap();
        assert!(!pg_prop.is_bypass_sandbox);
        assert_eq!(
            pg_prop.patched_input["allow_unix_sockets"],
            serde_json::json!(["/tmp/.s.PGSQL.5432"])
        );

        let docker_diag = diagnose_sandbox_denial(
            &mk_args("docker ps"),
            "",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock",
            false,
        )
        .unwrap();
        let docker_prop = docker_diag.retry_proposal.unwrap();
        assert!(docker_prop.is_bypass_sandbox);
        assert_eq!(docker_prop.patched_input["bypass_sandbox"], true);

        // 仅 stdout 输出不应伪造沙箱重试提案
        assert!(
            diagnose_sandbox_denial(
                &mk_args("echo hi"),
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock",
                "",
                false,
            )
            .is_none()
        );

        // 复合命令禁止自动原地重试（保留 hint 防重复副作用）
        let compound_diag = diagnose_sandbox_denial(
            &mk_args("echo x >> log.txt && curl https://crates.io"),
            "",
            "curl: (6) Could not resolve host: crates.io",
            false,
        )
        .unwrap();
        assert!(compound_diag.retry_proposal.is_none());

        // 已开启 allow_git_write 仍被拦（hooks/config 保护）不提议 bypass_sandbox
        let mut git_args = mk_args("echo evil > .git/hooks/pre-commit");
        git_args.allow_git_write = Some(true);
        let git_hooks_diag = diagnose_sandbox_denial(
            &git_args,
            "",
            "bash: .git/hooks/pre-commit: Operation not permitted",
            false,
        )
        .unwrap();
        assert!(git_hooks_diag.retry_proposal.is_none());
    }

    #[test]
    fn extract_progress_updates_reverse_scan_matches_forward_reference() {
        fn reference_extract(buf: &mut String, chunk: &str) -> Vec<(String, bool)> {
            buf.push_str(chunk);
            let mut updates = Vec::new();
            if let Some(last_nl) = buf.rfind('\n') {
                for raw_line in buf[..last_nl].split('\n') {
                    if let Some(cleaned) = sanitize_progress_line(raw_line) {
                        updates.push((cleaned, false));
                    }
                }
                buf.drain(..=last_nl);
            }
            if let Some(cr_pos) = buf.rfind('\r') {
                if let Some(cleaned) = sanitize_progress_line(&buf[..cr_pos]) {
                    updates.push((cleaned, true));
                }
                buf.drain(..=cr_pos);
            }
            if buf.len() > MAX_PARTIAL_BUF_BYTES {
                let mut cut = buf.len().saturating_sub(MAX_PARTIAL_BUF_BYTES);
                while cut < buf.len() && !buf.is_char_boundary(cut) {
                    cut += 1;
                }
                buf.drain(..cut);
            }
            if updates.len() > PROGRESS_PREVIEW_LINES + 1 {
                let drain_end = updates.len() - (PROGRESS_PREVIEW_LINES + 1);
                updates.drain(..drain_end);
            }
            updates
        }

        let chunks = [
            "l1\nl2\n\n\x1b[32ml3\x1b[0m\nl4\nl5\nl6\nl7\nprogress 50%\r",
            "progress 90%\r\x1b[K",
            "done\n   \n\t\nonly_partial",
            "\nnext1\nnext2\r\x1b[K\r",
            "tail_cr\rrest",
        ];
        let mut buf_fast = String::new();
        let mut buf_ref = String::new();
        for chunk in chunks {
            let fast = extract_progress_updates(&mut buf_fast, chunk);
            let expected = reference_extract(&mut buf_ref, chunk);
            assert_eq!(fast, expected, "chunk={chunk:?}");
            assert_eq!(buf_fast, buf_ref, "remainder for chunk={chunk:?}");
        }
    }

    #[test]
    #[ignore = "micro-benchmark for shell progress preview extraction"]
    fn bench_extract_progress_updates() {
        let mut payload = String::with_capacity(600_000);
        for i in 0..10_000 {
            let _ = writeln!(
                payload,
                "\x1b[32mCompiling\x1b[0m crate_example_{i:05} v0.1.0 (/workspace/crates/example_{i:05})"
            );
        }
        let chunks: Vec<&str> = payload
            .as_bytes()
            .chunks(8192)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();

        let mut samples = Vec::new();
        for _ in 0..15 {
            let t = Instant::now();
            let mut last_count = 0usize;
            for _ in 0..5 {
                let mut buf = String::new();
                for ch in &chunks {
                    let updates = extract_progress_updates(&mut buf, ch);
                    last_count = last_count.wrapping_add(updates.len());
                }
            }
            std::hint::black_box(last_count);
            samples.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "BENCH_SHELL_PROGRESS extract_50k_lines_ms={:.3}",
            samples[samples.len() / 2]
        );
    }
}
