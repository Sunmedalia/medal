//! Linux 内置单二进制自派发沙箱执行器（Landlock LSM + Seccomp-BPF + `--unshare-net` 代理中继）。
//!
//! # 架构设计（借鉴 OpenAI Codex `codex-linux-sandbox` 的 arg0/自派发模式，100% 零 `unsafe`）
//! - `medal` 二进制在 `main()` 启动 Tokio 异步运行时**之前**检查首个参数是否为
//!   [`LINUX_SANDBOX_HELPER_ARG`]；若命中则同步执行本模块并直接 `exec` 目标程序，
//!   彻底规避多线程进程中 `unsafe CommandExt::pre_exec` 的 async-signal-safety 风险，
//!   且无需向用户分发额外外部辅助二进制；
//! - **Landlock 降级模式（Docker/K8s 无 `CLONE_NEWUSER`）**：调用内核 `landlock` 规则集收紧文件写入
//!   边界（仅允许工作区、`/tmp`、`extra_writable_paths` 与标准 `/dev/null` 等设备节点）并叠加
//!   Seccomp-BPF 阻断高危提权/逃逸系统调用与非授权网络套接字；
//! - **`bwrap` 纵深防御模式**：在 `bwrap` 挂载/PID/网络命名空间内部再次施加 Seccomp-BPF 过滤；
//!   当配置了 `allowed_domains` 域名白名单代理时，采用两阶段自派发在隔离网络命名空间内部启动
//!   `127.0.0.1:<ephemeral> <-> proxy.sock` 双向中继并把 `HTTP_PROXY`/`HTTPS_PROXY` 指向隔离回环端口，
//!   使 `--unshare-net` 与受控域名代理在 Linux 上真正闭环。

use std::ffi::{OsStr, OsString};
#[cfg(all(unix, any(target_os = "linux", test)))]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use medal_core::SandboxError;
use serde::{Deserialize, Serialize};

/// 触发内置 Linux 沙箱自派发模式的隐藏内部参数。
pub const LINUX_SANDBOX_HELPER_ARG: &str = "__internal-linux-sandbox";

/// 挂载进 `bwrap --unshare-net` 沙箱内部的宿主机代理桥接 Unix Domain Socket 路径。
pub const SANDBOX_PROXY_UDS_MOUNT_PATH: &str = "/tmp/.medal-proxy.sock";

/// 标记当前进程可执行文件（如 `medal` CLI）是否支持 [`LINUX_SANDBOX_HELPER_ARG`] 自派发。
///
/// 在 `medal` 的 `main()` 启动时置为 `true`；而在 `cargo test` 单元测试二进制（`libtest`）中
/// 保持 `false`，防止测试进程误向 `libtest` 传入隐藏子命令参数。
static CURRENT_EXE_SUPPORTS_HELPER: AtomicBool = AtomicBool::new(false);

/// 注册当前可执行文件支持内置 Linux 沙箱自派发（由 `medal` 入口在启动阶段调用一次）。
pub fn register_current_exe_as_linux_helper() {
    CURRENT_EXE_SUPPORTS_HELPER.store(true, Ordering::Release);
}

/// 查询当前可执行文件是否已注册支持内置 Linux 沙箱自派发。
pub fn current_exe_supports_linux_helper() -> bool {
    CURRENT_EXE_SUPPORTS_HELPER.load(Ordering::Acquire)
}

/// 解析可用的内置自派发 Linux 沙箱可执行文件路径（仅当已注册且路径存在时返回）。
pub fn resolve_builtin_linux_helper() -> Option<PathBuf> {
    if !current_exe_supports_linux_helper() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
    resolved.is_file().then_some(resolved)
}

/// Seccomp-BPF 层对网络套接字的控制模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeccompNetworkMode {
    /// 不在 Seccomp 层阻断网络（由外部 `bwrap --unshare-net` 隔离，或命令已获准联网）。
    AllowAll,
    /// 在 Seccomp 层拦截 `AF_INET` / `AF_INET6` / `AF_PACKET` 套接字创建（供无 `bwrap` 的纯 Landlock 无网模式使用）。
    BlockAll,
}

/// 主进程序列化传给内置 Linux 沙箱自派发执行器的强类型执行计划。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct LinuxSandboxExecPlan {
    /// 是否施加内核 Landlock LSM 文件系统写约束。
    pub apply_landlock: bool,
    /// 是否施加内核 Seccomp-BPF 系统调用过滤（含 `PR_SET_NO_NEW_PRIVS`）。
    pub apply_seccomp: bool,
    /// Seccomp 网络套接字控制策略。
    pub seccomp_network_mode: SeccompNetworkMode,
    /// 是否为只读工作区模式（为 `true` 时 Landlock 禁止一切普通路径写入）。
    pub read_only_workspace: bool,
    /// 允许写入的宿主机目录/文件路径列表（仅在 `apply_landlock && !read_only_workspace` 时生效）。
    #[serde(default)]
    pub rw_paths: Vec<PathBuf>,
    /// 声明的只读根/受保护子路径列表（用于审计与诊断）。
    #[serde(default)]
    pub ro_paths: Vec<PathBuf>,
    /// Seccomp 需阻断的高危系统调用名称列表。
    #[serde(default)]
    pub blocked_syscalls: Vec<String>,
    /// `bwrap --unshare-net` 代理桥接模式：沙箱内挂载的宿主机 UDS 路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_uds_path: Option<PathBuf>,
    /// 内部两阶段执行标记：为 `true` 时不再启动外层 TCP↔UDS 代理中继，直接施加规则并 `exec`。
    #[serde(default)]
    pub inner_apply_only: bool,
}

/// 构造调用内置自派发执行器所需的参数列表：
/// `["__internal-linux-sandbox", "--plan", "<json>", "--", "<program>", ...args]`。
pub fn build_self_helper_args(
    plan: &LinuxSandboxExecPlan,
    program: &str,
    args: &[String],
) -> Result<Vec<OsString>, SandboxError> {
    let json = serde_json::to_string(plan).map_err(|err| SandboxError::ExecutionFailed {
        message: format!("failed to serialize Linux sandbox exec plan: {err}"),
    })?;
    let mut out = Vec::with_capacity(args.len() + 5);
    out.push(OsString::from(LINUX_SANDBOX_HELPER_ARG));
    out.push(OsString::from("--plan"));
    out.push(OsString::from(json));
    out.push(OsString::from("--"));
    out.push(OsString::from(program));
    for arg in args {
        out.push(OsString::from(arg));
    }
    Ok(out)
}

/// 判断命令行参数是否命中内置 Linux 沙箱自派发入口。
pub fn is_linux_sandbox_helper_invocation(args: &[OsString]) -> bool {
    args.get(1)
        .is_some_and(|arg| arg == OsStr::new(LINUX_SANDBOX_HELPER_ARG))
}

/// 纯函数：解析自派发参数列表，返回 `(plan, program, program_args)`。
pub fn parse_helper_invocation(
    args: &[OsString],
) -> Result<(LinuxSandboxExecPlan, OsString, Vec<OsString>), String> {
    if !is_linux_sandbox_helper_invocation(args) {
        return Err("not a Linux sandbox helper invocation".to_owned());
    }
    let mut idx = 2usize;
    let mut plan_json: Option<String> = None;
    while idx < args.len() {
        let cur = &args[idx];
        if cur == OsStr::new("--") {
            idx += 1;
            break;
        }
        if cur == OsStr::new("--plan") {
            let Some(val) = args.get(idx + 1) else {
                return Err("missing JSON value after --plan".to_owned());
            };
            let text = val
                .to_str()
                .ok_or_else(|| "non-UTF-8 JSON payload for --plan".to_owned())?;
            plan_json = Some(text.to_owned());
            idx += 2;
            continue;
        }
        return Err(format!(
            "unexpected helper argument '{}'",
            cur.to_string_lossy()
        ));
    }

    let raw_plan = plan_json.ok_or_else(|| "missing required --plan argument".to_owned())?;
    let plan: LinuxSandboxExecPlan = serde_json::from_str(&raw_plan)
        .map_err(|err| format!("invalid Linux sandbox plan JSON: {err}"))?;
    let Some(program) = args.get(idx).cloned() else {
        return Err("missing target program after '--'".to_owned());
    };
    let prog_args = args[idx + 1..].to_vec();
    Ok((plan, program, prog_args))
}

/// 检查当前进程 `std::env::args_os()`：若命中内置 Linux 沙箱自派发入口则同步执行并返回退出码，
/// 否则立即返回 `None` 交由常规 CLI 入口继续执行。
pub fn maybe_run_linux_sandbox_helper_from_env() -> Option<ExitCode> {
    let args: Vec<OsString> = std::env::args_os().collect();
    if !is_linux_sandbox_helper_invocation(&args) {
        return None;
    }
    Some(run_linux_sandbox_helper(&args))
}

/// 执行解析后的内置 Linux 沙箱自派发逻辑。
pub fn run_linux_sandbox_helper(args: &[OsString]) -> ExitCode {
    let (plan, program, prog_args) = match parse_helper_invocation(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("medal-linux-sandbox: {err}");
            return ExitCode::from(2);
        }
    };

    #[cfg(target_os = "linux")]
    {
        linux_impl::execute_plan(&plan, &program, &prog_args)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (plan, program, prog_args);
        eprintln!(
            "medal-linux-sandbox: built-in Linux sandbox helper is only supported on Linux (current OS: {})",
            std::env::consts::OS
        );
        ExitCode::from(2)
    }
}

/// 宿主机侧 `bwrap --unshare-net` 代理桥接器：在私有临时目录绑定 Unix Domain Socket，
/// 将来自隔离网络命名空间的连接安全转发到宿主机 `LocalDomainProxy`（`127.0.0.1:<port>`）。
///
/// 持有 [`Drop`] 守卫：命令结束、超时或取消后自动关闭监听协程并清理临时目录。
#[cfg(all(unix, any(target_os = "linux", test)))]
pub(crate) struct HostProxyUdsBridge {
    _temp_dir: tempfile::TempDir,
    socket_path: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
}

#[cfg(all(unix, any(target_os = "linux", test)))]
impl std::fmt::Debug for HostProxyUdsBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostProxyUdsBridge")
            .field("socket_path", &self.socket_path)
            .finish_non_exhaustive()
    }
}

#[cfg(all(unix, any(target_os = "linux", test)))]
impl Drop for HostProxyUdsBridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(all(unix, any(target_os = "linux", test)))]
impl HostProxyUdsBridge {
    /// 启动宿主机侧 UDS -> `127.0.0.1:<host_proxy_port>` 异步双向桥接任务。
    pub(crate) fn start(host_proxy_port: u16) -> Result<Self, SandboxError> {
        use std::os::unix::fs::PermissionsExt as _;

        let temp_dir = tempfile::Builder::new()
            .prefix("medal-proxy-bridge-")
            .tempdir()
            .map_err(|err| SandboxError::ExecutionFailed {
                message: format!("failed to create proxy bridge directory: {err}"),
            })?;
        let socket_path = temp_dir.path().join("proxy.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).map_err(|err| {
            SandboxError::ExecutionFailed {
                message: format!(
                    "failed to bind proxy bridge socket '{}': {err}",
                    socket_path.display()
                ),
            }
        })?;
        // 收紧 socket 权限为当前用户独占读写（仅同 UID 沙箱子进程可连）
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));

        let cancel = tokio_util::sync::CancellationToken::new();
        let child_cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = child_cancel.cancelled() => break,
                    accept_res = listener.accept() => {
                        let Ok((mut uds_stream, _)) = accept_res else {
                            break;
                        };
                        tokio::spawn(async move {
                            let target = std::net::SocketAddr::from(([127, 0, 0, 1], host_proxy_port));
                            if let Ok(mut tcp_stream) = tokio::net::TcpStream::connect(target).await {
                                let _ = tokio::io::copy_bidirectional(&mut uds_stream, &mut tcp_stream).await;
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            _temp_dir: temp_dir,
            socket_path,
            cancel,
        })
    }

    /// 返回宿主机侧 Unix Domain Socket 路径（用于 `--ro-bind` 挂载进 `bwrap`）。
    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io;
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::path::Path;
    use std::process::{Command, ExitCode};

    use landlock::{
        ABI, Access, AccessFs, BitFlags, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus,
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch, apply_filter,
    };

    use super::{LinuxSandboxExecPlan, SeccompNetworkMode, build_self_helper_args};

    const LINUX_EPERM: u16 = 1;
    const LINUX_AF_INET: u64 = 2;
    const LINUX_AF_INET6: u64 = 10;
    const LINUX_AF_PACKET: u64 = 17;

    pub(super) fn execute_plan(
        plan: &LinuxSandboxExecPlan,
        program: &OsString,
        prog_args: &[OsString],
    ) -> ExitCode {
        // 阶段 A：在 `bwrap --unshare-net` 隔离命名空间内启动本地 TCP <-> 宿主机 proxy.sock 转发层，
        // 并通过二阶段自派发让实际目标进程获得完整的 Seccomp-BPF 约束与 `exec`。
        if let Some(ref uds_path) = plan.proxy_uds_path
            && !plan.inner_apply_only
        {
            return run_with_netns_proxy_relay(plan, uds_path, program, prog_args);
        }

        // 阶段 B：直接向当前进程施加 Landlock + Seccomp-BPF 并 exec 目标命令
        if plan.apply_landlock
            && let Err(err) = apply_landlock_rules(plan)
        {
            eprintln!("medal-linux-sandbox: failed to apply Landlock rules: {err}");
            return ExitCode::from(126);
        }

        if plan.apply_seccomp
            && let Err(err) = apply_seccomp_filter(plan)
        {
            eprintln!("medal-linux-sandbox: failed to apply Seccomp-BPF filter: {err}");
            return ExitCode::from(126);
        }

        let err = Command::new(program).args(prog_args).exec();
        eprintln!(
            "medal-linux-sandbox: failed to exec '{}': {err}",
            program.to_string_lossy()
        );
        ExitCode::from(127)
    }

    fn run_with_netns_proxy_relay(
        plan: &LinuxSandboxExecPlan,
        uds_path: &Path,
        program: &OsString,
        prog_args: &[OsString],
    ) -> ExitCode {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) => {
                eprintln!(
                    "medal-linux-sandbox: failed to bind isolated loopback proxy relay: {err}"
                );
                return ExitCode::from(126);
            }
        };
        let local_port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => {
                eprintln!("medal-linux-sandbox: failed to inspect relay port: {err}");
                return ExitCode::from(126);
            }
        };

        let relay_uds = uds_path.to_path_buf();
        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(tcp_read) = incoming else {
                    break;
                };
                let target_uds = relay_uds.clone();
                std::thread::spawn(move || {
                    let Ok(uds_read) = UnixStream::connect(&target_uds) else {
                        return;
                    };
                    let Ok(mut tcp_write) = tcp_read.try_clone() else {
                        return;
                    };
                    let Ok(mut uds_write) = uds_read.try_clone() else {
                        return;
                    };
                    let mut tcp_in = tcp_read;
                    let mut uds_in = uds_read;
                    let t1 = std::thread::spawn(move || {
                        let _ = io::copy(&mut tcp_in, &mut uds_write);
                        let _ = uds_write.shutdown(std::net::Shutdown::Write);
                    });
                    let _ = io::copy(&mut uds_in, &mut tcp_write);
                    let _ = tcp_write.shutdown(std::net::Shutdown::Write);
                    let _ = t1.join();
                });
            }
        });

        let mut inner_plan = plan.clone();
        inner_plan.proxy_uds_path = None;
        inner_plan.inner_apply_only = true;

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                eprintln!(
                    "medal-linux-sandbox: failed to locate current_exe for inner exec: {err}"
                );
                return ExitCode::from(126);
            }
        };
        let prog_str = program.to_string_lossy().into_owned();
        let arg_strs: Vec<String> = prog_args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let inner_args = match build_self_helper_args(&inner_plan, &prog_str, &arg_strs) {
            Ok(a) => a,
            Err(err) => {
                eprintln!("medal-linux-sandbox: {err}");
                return ExitCode::from(126);
            }
        };

        let proxy_url = format!("http://127.0.0.1:{local_port}");
        let mut child_cmd = Command::new(exe);
        child_cmd
            .args(inner_args)
            .env("HTTP_PROXY", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("NO_PROXY", "localhost,127.0.0.1,::1")
            .env("no_proxy", "localhost,127.0.0.1,::1");

        match child_cmd.status() {
            Ok(status) => {
                if let Some(code) = status.code() {
                    ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
                } else if let Some(sig) = status.signal() {
                    let exit = 128i32.saturating_add(sig);
                    ExitCode::from(u8::try_from(exit.clamp(0, 255)).unwrap_or(1))
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("medal-linux-sandbox: failed to run inner sandboxed command: {err}");
                ExitCode::from(127)
            }
        }
    }

    fn file_rw_access(abi: ABI) -> BitFlags<AccessFs> {
        let mut flags = AccessFs::Execute | AccessFs::WriteFile | AccessFs::ReadFile;
        if abi >= ABI::V3 {
            flags |= AccessFs::Truncate;
        }
        flags & AccessFs::from_all(abi)
    }

    fn add_path_rule_if_exists(
        ruleset: &mut landlock::RulesetCreated,
        path: &Path,
        dir_access: BitFlags<AccessFs>,
        file_access: BitFlags<AccessFs>,
    ) -> Result<(), String> {
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(());
        };
        let access = if meta.is_dir() {
            dir_access
        } else {
            file_access
        };
        let fd = PathFd::new(path)
            .map_err(|err| format!("failed to open PathFd '{}': {err}", path.display()))?;
        ruleset
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|err| {
                format!(
                    "failed to add Landlock rule for '{}': {err}",
                    path.display()
                )
            })?;
        Ok(())
    }

    fn apply_landlock_rules(plan: &LinuxSandboxExecPlan) -> Result<(), String> {
        let abi = ABI::V5;
        let all_fs = AccessFs::from_all(abi);
        let read_fs = AccessFs::from_read(abi);
        let file_read = (AccessFs::Execute | AccessFs::ReadFile) & read_fs;
        let file_rw = file_rw_access(abi);

        let mut ruleset = Ruleset::default()
            .handle_access(all_fs)
            .map_err(|err| format!("failed to create Landlock ruleset: {err}"))?
            .create()
            .map_err(|err| format!("failed to instantiate Landlock ruleset: {err}"))?;

        // 放行整根只读，使系统库、工具链与工作区读访问正常工作，同时默认封锁全部写操作
        add_path_rule_if_exists(&mut ruleset, Path::new("/"), read_fs, file_read)?;

        // 始终允许向基础空设备节点写入（确保 `>/dev/null` 等常规重定向正常）
        for dev in [
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/tty",
            "/dev/urandom",
            "/dev/random",
        ] {
            add_path_rule_if_exists(&mut ruleset, Path::new(dev), all_fs, file_rw)?;
        }

        if !plan.read_only_workspace {
            for rw in &plan.rw_paths {
                add_path_rule_if_exists(&mut ruleset, rw, all_fs, file_rw)?;
            }
        }

        let status = ruleset
            .restrict_self()
            .map_err(|err| format!("landlock restrict_self failed: {err}"))?;
        if matches!(status.ruleset, RulesetStatus::NotEnforced) {
            return Err("kernel reported Landlock ruleset NotEnforced (fail-closed)".to_owned());
        }
        Ok(())
    }

    fn apply_seccomp_filter(plan: &LinuxSandboxExecPlan) -> Result<(), String> {
        let arch = current_target_arch()?;
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();

        for name in &plan.blocked_syscalls {
            if let Some(nr) = syscall_number(arch, name) {
                // 空条件列表表示无条件命中默认匹配动作（Errno(EPERM)）
                rules.entry(nr).or_default();
            }
        }

        if plan.seccomp_network_mode == SeccompNetworkMode::BlockAll
            && let Some(socket_nr) = syscall_number(arch, "socket")
        {
            let net_rules = rules.entry(socket_nr).or_default();
            for domain in [LINUX_AF_INET, LINUX_AF_INET6, LINUX_AF_PACKET] {
                let cond =
                    SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, domain)
                        .map_err(|err| {
                            format!("failed to build socket seccomp condition: {err}")
                        })?;
                let rule = SeccompRule::new(vec![cond])
                    .map_err(|err| format!("failed to build socket seccomp rule: {err}"))?;
                net_rules.push(rule);
            }
        }

        if rules.is_empty() {
            return Ok(());
        }

        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(u32::from(LINUX_EPERM)),
            arch,
        )
        .map_err(|err| format!("failed to construct seccomp filter: {err}"))?;
        let bpf: BpfProgram = filter
            .try_into()
            .map_err(|err| format!("failed to compile seccomp BPF program: {err}"))?;
        apply_filter(&bpf).map_err(|err| format!("failed to install seccomp BPF filter: {err}"))
    }

    fn current_target_arch() -> Result<TargetArch, String> {
        #[cfg(target_arch = "x86_64")]
        {
            Ok(TargetArch::x86_64)
        }
        #[cfg(target_arch = "aarch64")]
        {
            Ok(TargetArch::aarch64)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            Err(format!(
                "unsupported Linux architecture '{}' for seccomp-bpf",
                std::env::consts::ARCH
            ))
        }
    }

    fn syscall_number(arch: TargetArch, name: &str) -> Option<i64> {
        match arch {
            TargetArch::x86_64 => match name {
                "socket" => Some(41),
                "ptrace" => Some(101),
                "chroot" => Some(161),
                "mount" => Some(165),
                "umount2" => Some(166),
                "pivot_root" => Some(155),
                "init_module" => Some(175),
                "delete_module" => Some(176),
                "kexec_load" => Some(246),
                "add_key" => Some(248),
                "request_key" => Some(249),
                "keyctl" => Some(250),
                "perf_event_open" => Some(298),
                "process_vm_readv" => Some(310),
                "process_vm_writev" => Some(311),
                "finit_module" => Some(313),
                "kexec_file_load" => Some(320),
                "bpf" => Some(321),
                "userfaultfd" => Some(323),
                "io_uring_setup" => Some(425),
                "io_uring_enter" => Some(426),
                "io_uring_register" => Some(427),
                _ => None,
            },
            TargetArch::aarch64 => match name {
                "mount" => Some(40),
                "umount2" => Some(39),
                "pivot_root" => Some(41),
                "chroot" => Some(51),
                "init_module" => Some(105),
                "delete_module" => Some(106),
                "kexec_load" => Some(104),
                "ptrace" => Some(117),
                "socket" => Some(198),
                "add_key" => Some(217),
                "request_key" => Some(218),
                "keyctl" => Some(219),
                "perf_event_open" => Some(241),
                "process_vm_readv" => Some(270),
                "process_vm_writev" => Some(271),
                "finit_module" => Some(273),
                "bpf" => Some(280),
                "userfaultfd" => Some(282),
                "kexec_file_load" => Some(294),
                "io_uring_setup" => Some(425),
                "io_uring_enter" => Some(426),
                "io_uring_register" => Some(427),
                _ => None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_helper_plan_round_trips_through_cli_args() {
        let plan = LinuxSandboxExecPlan {
            apply_landlock: true,
            apply_seccomp: true,
            seccomp_network_mode: SeccompNetworkMode::BlockAll,
            read_only_workspace: false,
            rw_paths: vec![PathBuf::from("/workspace/repo"), PathBuf::from("/tmp")],
            ro_paths: vec![
                PathBuf::from("/workspace/repo/.git"),
                PathBuf::from("/workspace/repo/.medal"),
            ],
            blocked_syscalls: vec!["ptrace".to_owned(), "io_uring_setup".to_owned()],
            proxy_uds_path: Some(PathBuf::from(SANDBOX_PROXY_UDS_MOUNT_PATH)),
            inner_apply_only: false,
        };

        let mut argv = vec![OsString::from("/usr/local/bin/medal")];
        argv.extend(
            build_self_helper_args(&plan, "/bin/bash", &["-c".to_owned(), "echo ok".to_owned()])
                .unwrap(),
        );

        assert!(is_linux_sandbox_helper_invocation(&argv));
        let (parsed_plan, prog, prog_args) = parse_helper_invocation(&argv).unwrap();
        assert_eq!(parsed_plan, plan);
        assert_eq!(prog, OsString::from("/bin/bash"));
        assert_eq!(
            prog_args,
            vec![OsString::from("-c"), OsString::from("echo ok")]
        );
    }

    #[test]
    fn rejects_malformed_helper_invocations() {
        assert!(!is_linux_sandbox_helper_invocation(&[
            OsString::from("medal"),
            OsString::from("run"),
        ]));
        assert!(
            parse_helper_invocation(&[
                OsString::from("medal"),
                OsString::from(LINUX_SANDBOX_HELPER_ARG),
                OsString::from("--"),
                OsString::from("/bin/sh"),
            ])
            .is_err()
        );
        assert!(
            parse_helper_invocation(&[
                OsString::from("medal"),
                OsString::from(LINUX_SANDBOX_HELPER_ARG),
                OsString::from("--plan"),
                OsString::from("{}"),
                OsString::from("--"),
            ])
            .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_proxy_uds_bridge_forwards_traffic_to_loopback_target() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tcp_server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp_server.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            let (mut s, _) = tcp_server.accept().await.unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            s.write_all(b"pong").await.unwrap();
        });

        let bridge = HostProxyUdsBridge::start(port).unwrap();
        let mut client = tokio::net::UnixStream::connect(bridge.socket_path())
            .await
            .unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut resp = [0u8; 4];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"pong");
        server_task.await.unwrap();
    }
}
