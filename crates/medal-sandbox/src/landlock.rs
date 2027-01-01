//! Linux Landlock + Seccomp 降级沙箱（面向无 `CLONE_NEWUSER` 权限的 Docker / Kubernetes 容器）。
//!
//! # 设计定位
//! 在许多 CI 与容器环境（Docker / K8s）中，内核禁用了非特权 User Namespace（`CLONE_NEWUSER`），
//! 导致 Bubblewrap (`bwrap`) 无法运行。本模块提供不依赖 User Namespace 的 Linux 降级沙箱：
//! 1. **能力探测**：通过 `/sys/kernel/security/lsm` 与 `/proc/self/status` 零 `unsafe` 探测
//!    Landlock LSM 与 Seccomp 可用性；
//! 2. **声明式 Landlock + Seccomp 策略**：显式声明只读根路径、工作区可写路径、受保护 `.git`
//!    子路径、高危系统调用阻断列表（`ptrace` / `mount` / `bpf` / `kexec_load` 等）及
//!    `PR_SET_NO_NEW_PRIVS`（通过 `setpriv --no-new-privs` 零 `unsafe` 施加）；
//! 3. **可选受管辅助二进制**：若存在外部 Landlock/Seccomp 执行器（环境变量
//!    `MEDAL_LANDLOCK_HELPER`），自动透传策略 JSON 施加内核级 Landlock 规则集。

use std::collections::BTreeMap;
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
    default_denied_read_paths, default_protected_workspace_subpaths, expand_allow_read_paths,
    expand_host_socket_paths, normalize_extra_writable_path, protected_git_subpaths,
};
use crate::linux_helper::{
    LinuxSandboxExecPlan, SeccompNetworkMode, build_self_helper_args, resolve_builtin_linux_helper,
};
use crate::path_guard::WorkspacePathGuard;
use crate::process::{
    ResourceLimits, run_command, run_command_streaming, run_command_with_io, wrap_command_in_pty,
};

/// 可选外部 Landlock + Seccomp 辅助执行器路径环境变量。
pub const LANDLOCK_HELPER_ENV: &str = "MEDAL_LANDLOCK_HELPER";

/// 默认通过 Seccomp 阻断的高危内核提权/逃逸系统调用列表。
pub const DEFAULT_BLOCKED_SECCOMP_SYSCALLS: &[&str] = &[
    "ptrace",
    "process_vm_readv",
    "process_vm_writev",
    "mount",
    "umount2",
    "pivot_root",
    "chroot",
    "kexec_load",
    "kexec_file_load",
    "bpf",
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
    "userfaultfd",
    "perf_event_open",
    "init_module",
    "finit_module",
    "delete_module",
    "keyctl",
    "add_key",
    "request_key",
];

/// Linux 内核 Landlock / Seccomp 运行环境探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct LandlockProbe {
    /// 内核是否已加载 `landlock` LSM。
    pub landlock_enabled: bool,
    /// 内核是否支持 Seccomp（`CONFIG_SECCOMP`）。
    pub seccomp_supported: bool,
    /// 是否检测到 `setpriv` 可用于施加 `no-new-privs`。
    pub setpriv_available: bool,
    /// 是否检测到用户配置的外部 Landlock 辅助执行器。
    pub helper_binary: Option<PathBuf>,
    /// 是否存在可用的内置自派发执行器（当前 `medal` 二进制）。
    pub builtin_helper_available: bool,
}

impl LandlockProbe {
    /// 是否具备真正施加内核 Landlock LSM + Seccomp 隔离的条件
    /// （严禁仅有 `setpriv` 或仅有 Seccomp 无 Landlock 时伪装具备文件系统隔离）。
    pub const fn is_usable(&self) -> bool {
        self.landlock_enabled && (self.helper_binary.is_some() || self.builtin_helper_available)
    }
}

/// 探测当前主机是否支持 Linux Landlock + Seccomp 降级沙箱（纯文件读取，零 `unsafe`）。
pub fn probe_landlock_support() -> LandlockProbe {
    #[cfg(target_os = "linux")]
    {
        let lsm = std::fs::read_to_string("/sys/kernel/security/lsm").unwrap_or_default();
        let landlock_enabled = lsm.split(',').any(|s| s.trim() == "landlock");
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let seccomp_supported = status.lines().any(|l| l.starts_with("Seccomp:"));
        let setpriv_available =
            Path::new("/usr/bin/setpriv").is_file() || Path::new("/bin/setpriv").is_file();
        let helper_binary = std::env::var_os(LANDLOCK_HELPER_ENV)
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        let builtin_helper_available = resolve_builtin_linux_helper().is_some();
        LandlockProbe {
            landlock_enabled,
            seccomp_supported,
            setpriv_available,
            helper_binary,
            builtin_helper_available,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        LandlockProbe {
            landlock_enabled: false,
            seccomp_supported: false,
            setpriv_available: false,
            helper_binary: None,
            builtin_helper_available: false,
        }
    }
}

/// Landlock + Seccomp 降级沙箱配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandlockConfig {
    /// 是否将工作区以只读模式保护（对应 `--sandbox read-only`，禁止一切工作区写入）。
    pub read_only_workspace: bool,
    /// 允许读取的额外只读根目录（如会话 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 除工作区与 `/tmp` 外允许写入的目录。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区内保持只读的受保护子路径（默认 `[".git"]`）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 拒读的宿主机敏感路径。
    pub denied_read_paths: Vec<PathBuf>,
    /// 从默认敏感拒读清单中显式豁免允许只读访问的路径。
    pub allow_read_paths: Vec<PathBuf>,
    /// 显式允许连接的宿主机 Unix Domain Socket 路径（只读工作区模式下忽略）。
    pub allow_unix_sockets: Vec<PathBuf>,
    /// Seccomp 阻断系统调用列表。
    pub blocked_syscalls: Vec<String>,
    /// 可选外部 Landlock 辅助执行器路径（优先于内置自派发执行器）。
    pub helper_binary: Option<PathBuf>,
    /// 内置自派发 `medal` 二进制路径（由 [`resolve_builtin_linux_helper`] 自动填充）。
    pub builtin_helper_binary: Option<PathBuf>,
    /// 是否使用 `setpriv --no-new-privs` 禁止子进程通过 setuid/capabilities 提权。
    pub enforce_no_new_privs: bool,
    /// 子进程环境变量脱敏策略。
    pub env_policy: SandboxEnvPolicy,
    /// 子进程资源限额配置（Unix 上通过零 `unsafe` 的 POSIX `ulimit` 包装施加）。
    pub resource_limits: ResourceLimits,
}

impl Default for LandlockConfig {
    fn default() -> Self {
        Self {
            read_only_workspace: false,
            extra_read_only_paths: Vec::new(),
            extra_writable_paths: Vec::new(),
            protected_read_only_subpaths: default_protected_workspace_subpaths(false),
            denied_read_paths: Vec::new(),
            allow_read_paths: Vec::new(),
            allow_unix_sockets: Vec::new(),
            blocked_syscalls: DEFAULT_BLOCKED_SECCOMP_SYSCALLS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            helper_binary: std::env::var_os(LANDLOCK_HELPER_ENV)
                .map(PathBuf::from)
                .filter(|p| p.is_file()),
            builtin_helper_binary: resolve_builtin_linux_helper(),
            enforce_no_new_privs: true,
            env_policy: SandboxEnvPolicy::default(),
            resource_limits: ResourceLimits::default(),
        }
    }
}

/// 面向无 `CLONE_NEWUSER` 容器环境的 Linux Landlock + Seccomp 降级 [`ExecutionSandbox`]。
#[derive(Debug, Clone)]
pub struct LandlockSandbox {
    guard: WorkspacePathGuard,
    config: LandlockConfig,
}

impl LandlockSandbox {
    /// 创建绑定到指定工作区根目录的 [`LandlockSandbox`]。
    pub fn new(workspace_root: &Path, mut config: LandlockConfig) -> Result<Self, SandboxError> {
        let base_guard = WorkspacePathGuard::new(workspace_root)?;
        let canon_ws = base_guard.canonical_root().to_path_buf();
        let mut allow_reads = Vec::new();
        for raw in std::mem::take(&mut config.allow_read_paths) {
            for resolved in expand_allow_read_paths(&raw, &canon_ws) {
                if !allow_reads.contains(&resolved) {
                    allow_reads.push(resolved);
                }
            }
        }
        config.allow_read_paths = allow_reads;

        let mut allow_sockets = Vec::new();
        if config.read_only_workspace {
            config.allow_unix_sockets.clear();
        } else {
            for raw in std::mem::take(&mut config.allow_unix_sockets) {
                for sock in expand_host_socket_paths(&raw, &canon_ws) {
                    if !allow_sockets.contains(&sock) {
                        allow_sockets.push(sock);
                    }
                }
            }
        }
        config.allow_unix_sockets = allow_sockets;

        let extra_denied = std::mem::take(&mut config.denied_read_paths);
        let mut denied_reads = Vec::new();
        for (is_explicit, raw) in default_denied_read_paths(&canon_ws)
            .into_iter()
            .map(|p| (false, p))
            .chain(extra_denied.into_iter().map(|p| (true, p)))
        {
            let resolved = crate::env::canonicalize_or_parent(&raw);
            if canon_ws.starts_with(&resolved) || (!is_explicit && resolved.starts_with(&canon_ws))
            {
                continue;
            }
            if config
                .allow_read_paths
                .iter()
                .any(|allowed| resolved == *allowed || resolved.starts_with(allowed))
                || config.allow_unix_sockets.contains(&resolved)
            {
                continue;
            }
            if is_explicit
                && resolved.starts_with(&canon_ws)
                && !config.protected_read_only_subpaths.contains(&resolved)
            {
                config.protected_read_only_subpaths.push(resolved.clone());
            }
            if !denied_reads.contains(&resolved) {
                denied_reads.push(resolved);
            }
        }
        config.denied_read_paths = denied_reads;
        let resolved_denied: Vec<PathBuf> = config
            .denied_read_paths
            .iter()
            .map(|p| crate::env::canonicalize_or_parent(p))
            .collect();
        let safe_extra_ro: Vec<PathBuf> = config
            .extra_read_only_paths
            .iter()
            .filter(|raw| {
                let resolved = crate::env::canonicalize_or_parent(raw);
                !canon_ws.starts_with(&resolved)
                    && !resolved_denied
                        .iter()
                        .any(|denied| denied == &resolved || denied.starts_with(&resolved))
            })
            .cloned()
            .collect();
        let guard = base_guard.with_read_only_roots(safe_extra_ro);
        Ok(Self { guard, config })
    }

    /// 导出结构化 Landlock + Seccomp 策略描述（便于审计日志、诊断与辅助执行器消费）。
    pub fn build_policy_descriptor(&self, allow_network: bool) -> BTreeMap<String, Vec<String>> {
        let mut map = BTreeMap::new();
        let canon_ws = self.guard.canonical_root();
        let mut writable_roots: Vec<PathBuf> = if self.config.read_only_workspace {
            Vec::new()
        } else {
            let mut rw = vec![
                canon_ws.to_path_buf(),
                crate::env::canonicalize_or_parent(Path::new("/tmp")),
            ];
            for p in &self.config.extra_writable_paths {
                rw.push(crate::env::canonicalize_or_parent(p));
            }
            rw
        };
        let writable_paths = if self.config.read_only_workspace {
            Vec::new()
        } else {
            let mut rw = vec![canon_ws.display().to_string(), "/tmp".to_owned()];
            for p in &self.config.extra_writable_paths {
                rw.push(p.display().to_string());
            }
            rw
        };
        if !self.config.read_only_workspace {
            writable_roots.push(PathBuf::from("/tmp"));
        }
        let resolved_denied: Vec<PathBuf> = self
            .config
            .denied_read_paths
            .iter()
            .map(|p| crate::env::canonicalize_or_parent(p))
            .collect();
        let mut read_only_paths: Vec<String> = self
            .guard
            .extra_read_only_roots()
            .iter()
            .filter(|ro_root| {
                !canon_ws.starts_with(ro_root)
                    && !writable_roots.iter().any(|w| w.starts_with(ro_root))
                    && !resolved_denied
                        .iter()
                        .any(|denied| ro_root.starts_with(denied) || denied.starts_with(ro_root))
            })
            .chain(self.config.protected_read_only_subpaths.iter())
            .map(|p| {
                if p.is_absolute() {
                    p.display().to_string()
                } else {
                    canon_ws.join(p).display().to_string()
                }
            })
            .collect();
        if self.config.read_only_workspace {
            let ws = self.guard.canonical_root().display().to_string();
            if !read_only_paths.contains(&ws) {
                read_only_paths.push(ws);
            }
        }
        let denied: Vec<String> = self
            .config
            .denied_read_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let allow_reads: Vec<String> = self
            .config
            .allow_read_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let allow_sockets: Vec<String> = if self.config.read_only_workspace {
            Vec::new()
        } else {
            self.config
                .allow_unix_sockets
                .iter()
                .map(|p| p.display().to_string())
                .collect()
        };

        map.insert("rw_paths".to_owned(), writable_paths);
        map.insert("ro_paths".to_owned(), read_only_paths);
        map.insert("denied_read_paths".to_owned(), denied);
        map.insert("allow_read_paths".to_owned(), allow_reads);
        map.insert("allow_unix_sockets".to_owned(), allow_sockets);
        map.insert(
            "blocked_syscalls".to_owned(),
            self.config.blocked_syscalls.clone(),
        );
        map.insert("allow_network".to_owned(), vec![allow_network.to_string()]);
        map
    }

    /// 将策略描述序列化为紧凑 JSON 字符串（供外部 `MEDAL_LANDLOCK_HELPER` 消费）。
    pub fn policy_descriptor_json(&self, allow_network: bool) -> String {
        let desc = self.build_policy_descriptor(allow_network);
        let mut out = String::from("{");
        for (i, (k, vals)) in desc.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(&mut out, k);
            out.push_str(":[");
            for (j, v) in vals.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                push_json_string(&mut out, v);
            }
            out.push(']');
        }
        out.push('}');
        out
    }

    /// 是否具备真实的内核 Landlock + Seccomp 执行器（外部 helper 或内置单二进制自派发）。
    pub const fn has_kernel_enforcer(&self) -> bool {
        self.config.helper_binary.is_some() || self.config.builtin_helper_binary.is_some()
    }

    /// 构造传给内置自派发执行器的 [`LinuxSandboxExecPlan`]（合并并校验单次 `CommandSpec.sandbox_overrides`）。
    pub fn build_exec_plan(
        &self,
        spec: &CommandSpec,
    ) -> Result<LinuxSandboxExecPlan, SandboxError> {
        if spec.sandbox_overrides.has_user_overrides() && self.config.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "per-command sandbox overrides are disabled in read-only workspace mode"
                    .to_owned(),
            });
        }
        let canon_ws = self.guard.canonical_root();
        // 统一校验单次 allow_read_paths 与 allow_unix_sockets，拒绝 `/` / `$HOME` / `..` 等不安全路径
        for raw in &spec.sandbox_overrides.allow_read_paths {
            if expand_allow_read_paths(raw, canon_ws).is_empty() {
                return Err(SandboxError::PathResolutionFailed {
                    path: raw.clone(),
                    message: "refusing unsafe per-command allow-read path".to_owned(),
                });
            }
        }
        for raw in &spec.sandbox_overrides.allow_unix_sockets {
            if expand_host_socket_paths(raw, canon_ws).is_empty() {
                return Err(SandboxError::PathResolutionFailed {
                    path: raw.clone(),
                    message: "refusing unsafe per-command Unix socket path".to_owned(),
                });
            }
        }

        let mut rw_paths = if self.config.read_only_workspace {
            Vec::new()
        } else {
            let mut rw = vec![canon_ws.to_path_buf(), PathBuf::from("/tmp")];
            for p in &self.config.extra_writable_paths {
                let norm = crate::env::canonicalize_or_parent(p);
                if !rw.contains(&norm) {
                    rw.push(norm);
                }
            }
            for raw in &spec.sandbox_overrides.extra_writable_paths {
                let norm = normalize_extra_writable_path(raw, canon_ws).ok_or_else(|| {
                    SandboxError::PathResolutionFailed {
                        path: raw.clone(),
                        message: "refusing unsafe per-command writable path".to_owned(),
                    }
                })?;
                if !rw.contains(&norm) {
                    rw.push(norm);
                }
            }
            rw
        };
        rw_paths.sort();
        rw_paths.dedup();

        let dot_git = canon_ws.join(".git");
        let mut protected_ro_paths: Vec<PathBuf> = self
            .config
            .protected_read_only_subpaths
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else {
                    canon_ws.join(p)
                }
            })
            .collect();
        if spec.sandbox_overrides.allow_git_write && !self.config.read_only_workspace {
            protected_ro_paths.retain(|p| p != &dot_git);
            for rel in protected_git_subpaths(true) {
                let sub = canon_ws.join(rel);
                if !protected_ro_paths.contains(&sub) {
                    protected_ro_paths.push(sub);
                }
            }
        }

        // 若启用了本地白名单代理（`local_proxy_port.is_some()`），纯 Landlock 模式下通过
        // `ProxyPortOnly { port }` 由 Landlock ABI v4+ 锁死单端口 TCP 并由 Seccomp 拦截非 TCP 协议，
        // 严禁退化为 `AllowAll` 全网放通。
        let seccomp_network_mode = if spec.allow_network {
            SeccompNetworkMode::AllowAll
        } else if let Some(port) = spec.sandbox_overrides.local_proxy_port {
            SeccompNetworkMode::ProxyPortOnly { port }
        } else {
            SeccompNetworkMode::BlockAll
        };

        let probe = probe_landlock_support();
        Ok(LinuxSandboxExecPlan {
            // Fail-closed：在内核启用 LandlockSandbox 时始终强制施加 Landlock 文件系统约束
            apply_landlock: true,
            apply_seccomp: probe.seccomp_supported || !self.config.blocked_syscalls.is_empty(),
            seccomp_network_mode,
            read_only_workspace: self.config.read_only_workspace,
            rw_paths,
            ro_paths: protected_ro_paths,
            blocked_syscalls: self.config.blocked_syscalls.clone(),
            proxy_uds_path: None,
            inner_apply_only: true,
        })
    }

    fn policy_descriptor_json_for_spec(&self, spec: &CommandSpec) -> Result<String, SandboxError> {
        let mut desc = self.build_policy_descriptor(spec.allow_network);
        let canon_ws = self.guard.canonical_root();
        let overrides = &spec.sandbox_overrides;
        if !self.config.read_only_workspace {
            if let Some(rw) = desc.get_mut("rw_paths") {
                for raw in &overrides.extra_writable_paths {
                    let norm = normalize_extra_writable_path(raw, canon_ws).ok_or_else(|| {
                        SandboxError::PathResolutionFailed {
                            path: raw.clone(),
                            message: "refusing unsafe per-command writable path".to_owned(),
                        }
                    })?;
                    let s = norm.display().to_string();
                    if !rw.contains(&s) {
                        rw.push(s);
                    }
                }
            }
            if let Some(socks) = desc.get_mut("allow_unix_sockets") {
                for raw in &overrides.allow_unix_sockets {
                    let expanded = expand_host_socket_paths(raw, canon_ws);
                    if expanded.is_empty() {
                        return Err(SandboxError::PathResolutionFailed {
                            path: raw.clone(),
                            message: "refusing unsafe per-command Unix socket path".to_owned(),
                        });
                    }
                    for sock in expanded {
                        let s = sock.display().to_string();
                        if !socks.contains(&s) {
                            socks.push(s);
                        }
                    }
                }
            }
            if overrides.allow_git_write
                && let Some(ro) = desc.get_mut("ro_paths")
            {
                let dot_git_str = canon_ws.join(".git").display().to_string();
                ro.retain(|p| p != &dot_git_str);
                for rel in protected_git_subpaths(true) {
                    let s = canon_ws.join(rel).display().to_string();
                    if !ro.contains(&s) {
                        ro.push(s);
                    }
                }
            }
        }
        if let Some(reads) = desc.get_mut("allow_read_paths") {
            for raw in &overrides.allow_read_paths {
                let expanded = expand_allow_read_paths(raw, canon_ws);
                if expanded.is_empty() {
                    return Err(SandboxError::PathResolutionFailed {
                        path: raw.clone(),
                        message: "refusing unsafe per-command allow-read path".to_owned(),
                    });
                }
                for resolved in expanded {
                    let s = resolved.display().to_string();
                    if !reads.contains(&s) {
                        reads.push(s);
                    }
                }
            }
        }
        if let Some(port) = overrides.local_proxy_port {
            desc.insert("local_proxy_port".to_owned(), vec![port.to_string()]);
        }

        let mut out = String::from("{");
        for (i, (k, vals)) in desc.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(&mut out, k);
            out.push_str(":[");
            for (j, v) in vals.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                push_json_string(&mut out, v);
            }
            out.push(']');
        }
        out.push('}');
        Ok(out)
    }

    fn build_command(&self, spec: &CommandSpec) -> Result<Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let (program, args) = self
            .config
            .resource_limits
            .wrap_command(&spec.program, &spec.args);
        if spec.bypass_sandbox {
            if self.config.read_only_workspace {
                return Err(SandboxError::ExecutionFailed {
                    message: "sandbox bypass is disabled in read-only workspace mode".to_owned(),
                });
            }
            let mut cmd = Command::new(&program);
            cmd.args(&args).current_dir(safe_cwd);
            apply_bypass_env_clear(&mut cmd, &self.config.env_policy, &spec.env);
            return Ok(cmd);
        }
        if spec.sandbox_overrides.has_user_overrides() && self.config.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "per-command sandbox overrides are disabled in read-only workspace mode"
                    .to_owned(),
            });
        }
        let mut cmd = if let Some(helper) = &self.config.helper_binary {
            let policy_json = self.policy_descriptor_json_for_spec(spec)?;
            let mut c = Command::new(helper);
            c.arg("--workspace")
                .arg(self.guard.canonical_root())
                .arg("--policy-json")
                .arg(policy_json)
                .arg("--");
            c.arg(&program).args(&args);
            c
        } else if let Some(builtin) = &self.config.builtin_helper_binary {
            let plan = self.build_exec_plan(spec)?;
            let helper_args = build_self_helper_args(&plan, &program, &args)?;
            let mut c = Command::new(builtin);
            c.args(helper_args);
            c
        } else if self.config.enforce_no_new_privs && Path::new("/usr/bin/setpriv").is_file() {
            let mut c = Command::new("/usr/bin/setpriv");
            c.arg("--no-new-privs").arg("--").arg(&program).args(&args);
            c
        } else {
            let mut c = Command::new(&program);
            c.args(&args);
            c
        };

        cmd.current_dir(safe_cwd);
        apply_env_policy_for_network(
            &mut cmd,
            &self.config.env_policy,
            &spec.env,
            spec.allow_network,
        );
        Ok(cmd)
    }
}

#[async_trait]
impl ExecutionSandbox for LandlockSandbox {
    fn review_permissions(&self) -> serde_json::Value {
        let c = &self.config;
        serde_json::json!({
            "read_only_workspace": c.read_only_workspace,
            "protected_paths": c.protected_read_only_subpaths,
            "extra_writable_paths": c.extra_writable_paths,
            "allow_read_paths": c.allow_read_paths,
            "allow_unix_sockets": c.allow_unix_sockets,
            "scrub_secrets": c.env_policy.scrub_secrets,
            "pass_env": c.env_policy.pass_through,
            "network": false,
            "loopback": false,
        })
    }

    /// 仅当已配置外部 helper 或内置单二进制自派发执行器（真实施加 Landlock + Seccomp 内核规则）时返回 `true`，
    /// 杜绝仅有 `setpriv --no-new-privs` 时制造“已启用 OS 沙箱”的假象。
    fn is_os_sandboxed(&self) -> bool {
        self.has_kernel_enforcer()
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
                let protected = if rel.is_absolute() {
                    rel.clone()
                } else {
                    self.guard.canonical_root().join(rel)
                };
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

fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn landlock_policy_descriptor_contains_workspace_and_seccomp_syscalls() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret_dir = outside.path().join("secrets");
        let allowed_file = secret_dir.join("config.json");
        let sock_path = outside.path().join("docker.sock");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(&allowed_file, b"{}").unwrap();

        let sb = LandlockSandbox::new(
            ws.path(),
            LandlockConfig {
                denied_read_paths: vec![secret_dir],
                allow_read_paths: vec![allowed_file.clone()],
                allow_unix_sockets: vec![sock_path.clone()],
                ..LandlockConfig::default()
            },
        )
        .unwrap();
        let desc = sb.build_policy_descriptor(false);
        assert!(desc["blocked_syscalls"].iter().any(|s| s == "ptrace"));
        assert!(desc["blocked_syscalls"].iter().any(|s| s == "bpf"));
        assert_eq!(desc["allow_network"], vec!["false"]);
        assert!(
            desc["ro_paths"]
                .iter()
                .any(|p| Path::new(p).file_name() == Some(std::ffi::OsStr::new(".git")))
        );
        let canon_allowed = std::fs::canonicalize(&allowed_file).unwrap();
        assert!(
            desc["allow_read_paths"]
                .iter()
                .any(|p| p == &canon_allowed.display().to_string())
        );
        assert!(
            desc["allow_unix_sockets"]
                .iter()
                .any(|p| p.ends_with("docker.sock"))
        );

        let ro_sb = LandlockSandbox::new(
            ws.path(),
            LandlockConfig {
                read_only_workspace: true,
                allow_unix_sockets: vec![sock_path],
                ..LandlockConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            ro_sb.build_policy_descriptor(false)["allow_unix_sockets"],
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn landlock_sandbox_enforces_path_guard_and_executes_safely() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        let sb = LandlockSandbox::new(ws.path(), LandlockConfig::default()).unwrap();
        assert!(
            sb.validate_path(Path::new("../escape.txt"), PathAccess::Read)
                .is_err()
        );
        assert!(
            sb.validate_path(Path::new(".git/config"), PathAccess::Read)
                .is_ok()
        );
        assert!(
            sb.validate_path(Path::new(".git/config"), PathAccess::Write)
                .is_err()
        );
        assert!(sb.policy_descriptor_json(false).contains("\"ptrace\""));
        let out = sb
            .exec_with_io(
                CommandSpec {
                    program: "cat".to_owned(),
                    args: Vec::new(),
                    cwd: PathBuf::from("."),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                ProcessIoOptions {
                    stdin: Some(b"landlock_ok".to_vec()),
                    use_pty: false,
                },
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, "landlock_ok");

        // FD 级安全读写与受保护子路径/只读工作区校验
        sb.write_file_atomic(Path::new("ok.txt"), b"fd-data")
            .unwrap();
        let (_, mut file) = sb.open_file_read(Path::new("ok.txt")).unwrap();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut file, &mut content).unwrap();
        assert_eq!(content, "fd-data");
        assert!(
            sb.write_file_atomic(Path::new(".git/config"), b"no")
                .is_err()
        );

        let ro_sb = LandlockSandbox::new(
            ws.path(),
            LandlockConfig {
                read_only_workspace: true,
                ..LandlockConfig::default()
            },
        )
        .unwrap();
        assert!(ro_sb.open_file_read(Path::new("ok.txt")).is_ok());
        assert!(ro_sb.write_file_atomic(Path::new("ro.txt"), b"no").is_err());
        assert!(
            ro_sb
                .validate_path(Path::new("ro.txt"), PathAccess::Write)
                .is_err()
        );
        assert_eq!(ro_sb.build_policy_descriptor(false)["rw_paths"].len(), 0);
    }

    #[test]
    fn landlock_policy_skips_extra_ro_paths_inside_denied_or_enclosing_ws() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let ws = repo.join("sub");
        let fake_home = tmp.path().join("fake_home");
        let fake_claude = fake_home.join(".claude");
        let skill_dir = fake_claude.join("skills/my-skill");
        let writable_parent = tmp.path().join("writable_root");
        let writable_child = writable_parent.join("cache");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::create_dir_all(&writable_child).unwrap();
        let skill_md = skill_dir.join("SKILL.md");
        let cred_file = fake_claude.join("credentials.json");
        std::fs::write(&skill_md, "body").unwrap();
        std::fs::write(&cred_file, "secret").unwrap();

        let sb = LandlockSandbox::new(
            &ws,
            LandlockConfig {
                extra_writable_paths: vec![writable_child],
                extra_read_only_paths: vec![
                    skill_dir.clone(),
                    fake_claude.clone(),
                    fake_home,
                    repo.clone(),
                    writable_parent.clone(),
                ],
                denied_read_paths: vec![fake_claude],
                ..LandlockConfig::default()
            },
        )
        .unwrap();

        assert!(sb.open_file_read(&skill_md).is_ok());
        assert!(sb.open_file_read(&cred_file).is_err());
        let desc = sb.build_policy_descriptor(false);
        let canon_skill = std::fs::canonicalize(&skill_dir)
            .unwrap()
            .display()
            .to_string();
        let canon_repo = std::fs::canonicalize(&repo).unwrap().display().to_string();
        let canon_writable_parent = std::fs::canonicalize(&writable_parent)
            .unwrap()
            .display()
            .to_string();
        assert!(!desc["ro_paths"].contains(&canon_skill));
        assert!(!desc["ro_paths"].contains(&canon_repo));
        assert!(!desc["ro_paths"].contains(&canon_writable_parent));
    }

    #[test]
    fn landlock_probe_and_sandbox_require_real_kernel_enforcer() {
        // 仅有 setpriv --no-new-privs 而无真实 helper 时绝不能宣称可用
        let probe_no_helper = LandlockProbe {
            landlock_enabled: true,
            seccomp_supported: true,
            setpriv_available: true,
            helper_binary: None,
            builtin_helper_available: false,
        };
        assert!(!probe_no_helper.is_usable());

        let probe_seccomp_only = LandlockProbe {
            landlock_enabled: false,
            seccomp_supported: true,
            setpriv_available: true,
            helper_binary: None,
            builtin_helper_available: true,
        };
        assert!(!probe_seccomp_only.is_usable());

        let probe_builtin = LandlockProbe {
            builtin_helper_available: true,
            ..probe_no_helper
        };
        assert!(probe_builtin.is_usable());

        let ws = tempfile::tempdir().unwrap();
        let without_enforcer = LandlockSandbox::new(
            ws.path(),
            LandlockConfig {
                helper_binary: None,
                builtin_helper_binary: None,
                ..LandlockConfig::default()
            },
        )
        .unwrap();
        assert!(!without_enforcer.is_os_sandboxed());

        let with_builtin = LandlockSandbox::new(
            ws.path(),
            LandlockConfig {
                helper_binary: None,
                builtin_helper_binary: Some(PathBuf::from("/usr/local/bin/medal")),
                ..LandlockConfig::default()
            },
        )
        .unwrap();
        assert!(with_builtin.is_os_sandboxed());

        let offline_spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: ws.path().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
            bypass_sandbox: false,
            sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
        };
        let offline_plan = with_builtin.build_exec_plan(&offline_spec).unwrap();
        assert_eq!(
            offline_plan.seccomp_network_mode,
            SeccompNetworkMode::BlockAll
        );
        assert!(
            offline_plan
                .blocked_syscalls
                .iter()
                .any(|s| s == "io_uring_setup")
        );
        assert!(
            offline_plan
                .ro_paths
                .iter()
                .any(|p| p.ends_with(".medal.toml"))
        );

        let proxy_spec = CommandSpec {
            sandbox_overrides: medal_core::CommandSandboxOverrides {
                local_proxy_port: Some(45_678),
                ..medal_core::CommandSandboxOverrides::default()
            },
            ..offline_spec
        };
        let proxy_plan = with_builtin.build_exec_plan(&proxy_spec).unwrap();
        assert_eq!(
            proxy_plan.seccomp_network_mode,
            SeccompNetworkMode::ProxyPortOnly { port: 45_678 }
        );
        assert!(proxy_plan.apply_landlock);
    }

    #[test]
    fn explicit_denied_read_paths_merge_with_defaults_and_protect_workspace_subpath() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        let ws_sessions = ws.join("sessions");
        let ext_sessions = root.path().join("ext-sessions");
        std::fs::create_dir_all(&ws_sessions).unwrap();
        std::fs::create_dir_all(&ext_sessions).unwrap();

        let sb = LandlockSandbox::new(
            &ws,
            LandlockConfig {
                denied_read_paths: vec![ws_sessions.clone(), ext_sessions.clone()],
                ..LandlockConfig::default()
            },
        )
        .unwrap();
        let canon_ws_sessions = std::fs::canonicalize(&ws_sessions).unwrap();
        let canon_ext_sessions = std::fs::canonicalize(&ext_sessions).unwrap();
        let desc = sb.build_policy_descriptor(false);
        assert!(
            desc["denied_read_paths"]
                .iter()
                .any(|p| p == &canon_ws_sessions.display().to_string())
        );
        assert!(
            desc["denied_read_paths"]
                .iter()
                .any(|p| p == &canon_ext_sessions.display().to_string())
        );
        assert!(
            desc["ro_paths"]
                .iter()
                .any(|p| p == &canon_ws_sessions.display().to_string())
        );
    }
}
