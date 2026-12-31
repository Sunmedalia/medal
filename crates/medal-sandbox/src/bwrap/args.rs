//! Bubblewrap 挂载分层参数构造、宿主控制面遮蔽清单与运行前 Git/挂载点 fail-closed 校验。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use medal_core::CommandSpec;
#[cfg(any(target_os = "linux", test))]
use medal_core::SandboxError;

use crate::env::canonicalize_or_parent;
#[cfg(any(target_os = "linux", test))]
use crate::env::{
    expand_allow_read_paths, expand_host_socket_paths, expand_protected_path, is_symlink,
    normalize_extra_writable_path, protected_git_subpaths, protected_workspace_control_subpaths,
    resolve_git_worktree_info,
};
use crate::linux_helper::{
    LinuxSandboxExecPlan, SANDBOX_PROXY_UDS_MOUNT_PATH, SeccompNetworkMode, build_self_helper_args,
};

use super::BubblewrapConfig;
#[cfg(any(target_os = "linux", test))]
use super::BubblewrapSandbox;

/// 默认需要遮蔽的常见 Linux 宿主控制面 Unix Socket（只读绑定挂载的 socket 仍允许 `connect()`，必须以 `/dev/null` 覆盖）。
const DEFAULT_HOST_CONTROL_SOCKETS: &[&str] = &[
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/run/podman/podman.sock",
    "/var/run/dbus/system_bus_socket",
    "/run/dbus/system_bus_socket",
    "/run/containerd/containerd.sock",
    "/var/run/containerd/containerd.sock",
];

/// 纯函数：生成 Linux 宿主运行时目录（`/run/user/$UID` / `$XDG_RUNTIME_DIR`）与控制面 Unix Socket 遮蔽清单，
/// 自动跳过与 `workspace_root` 重叠的路径。
pub fn default_linux_runtime_and_socket_masks(
    workspace_root: &Path,
    uid: Option<u32>,
    xdg_runtime_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let canon_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut candidates: Vec<PathBuf> = DEFAULT_HOST_CONTROL_SOCKETS
        .iter()
        .map(PathBuf::from)
        .collect();
    if let Some(u) = uid {
        candidates.push(PathBuf::from(format!("/run/user/{u}")));
    }
    if let Some(xdg) = xdg_runtime_dir
        && xdg.is_absolute()
    {
        candidates.push(xdg.to_path_buf());
    }

    let mut out = Vec::new();
    for raw in candidates {
        let resolved = canonicalize_or_parent(&raw);
        if resolved.starts_with(&canon_ws) || canon_ws.starts_with(&resolved) {
            continue;
        }
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

/// 纯函数：按安全分层顺序构造传给 `bwrap` 的 CLI 参数列表。
///
/// 设计意图：挂载顺序即安全契约——先整根 `--ro-bind / /`，再挂带 `--size` 限额的隔离 `--tmpfs /tmp`，
/// 接着按 `read_only_workspace` 以 `--ro-bind` 或 `--bind` 挂载工作区，固定防重命名挂载点，
/// 再对 `.git` 与只读白名单叠加 `--ro-bind`，最后叠加敏感目录/控制 socket 遮蔽。
pub fn build_bwrap_args(
    workspace_root: &Path,
    cwd: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    config: &BubblewrapConfig,
    spec: &CommandSpec,
    allow_network: bool,
) -> Vec<OsString> {
    build_bwrap_args_with_hardening(
        workspace_root,
        cwd,
        extra_writable,
        protected_read_only,
        &[],
        &[],
        &[],
        config,
        spec,
        allow_network,
    )
}

/// 纯函数：在 [`build_bwrap_args`] 基础上叠加敏感目录 `--size ... --tmpfs` 遮蔽、
/// 敏感文件/socket `/dev/null` 遮蔽与 `--unsetenv` 脱敏（不再使用 `--setenv` 暴露敏感值于 `/proc/<pid>/cmdline`）。
#[allow(clippy::too_many_arguments)]
pub fn build_bwrap_args_with_hardening(
    workspace_root: &Path,
    cwd: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    denied_read_dirs: &[PathBuf],
    denied_read_files: &[PathBuf],
    unset_env_keys: &[String],
    config: &BubblewrapConfig,
    spec: &CommandSpec,
    allow_network: bool,
) -> Vec<OsString> {
    build_bwrap_args_with_hardening_and_bridge(
        workspace_root,
        cwd,
        extra_writable,
        protected_read_only,
        denied_read_dirs,
        denied_read_files,
        unset_env_keys,
        config,
        spec,
        allow_network,
        None,
    )
    .unwrap_or_default()
}

/// 纯函数：完整版 `bwrap` 参数构造器，额外支持：
/// - `host_proxy_uds`：在 `--unshare-net` 隔离网络命名空间中以只读绑定宿主机代理桥接 Unix Socket
///   （`/tmp/.medal-proxy.sock`），并自动通过内置自派发执行器完成隔离回环代理转发；
/// - `config.apply_seccomp` + `config.builtin_helper_binary`：在 `bwrap` 命名空间内叠加 Seccomp-BPF 纵深过滤。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn build_bwrap_args_with_hardening_and_bridge(
    workspace_root: &Path,
    cwd: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    denied_read_dirs: &[PathBuf],
    denied_read_files: &[PathBuf],
    unset_env_keys: &[String],
    config: &BubblewrapConfig,
    spec: &CommandSpec,
    allow_network: bool,
    host_proxy_uds: Option<&Path>,
) -> Result<Vec<OsString>, medal_core::SandboxError> {
    let mut args = Vec::with_capacity(
        48 + spec.args.len()
            + denied_read_dirs.len() * 4
            + denied_read_files.len() * 3
            + unset_env_keys.len() * 2,
    );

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
    if config.unshare_ipc {
        args.push(OsString::from("--unshare-ipc"));
    }
    if config.unshare_uts {
        args.push(OsString::from("--unshare-uts"));
    }
    if config.cap_drop_all {
        args.extend([OsString::from("--cap-drop"), OsString::from("ALL")]);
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

    // 隔离 `/tmp` tmpfs 置于工作区与 `spill_dir` 之前，使位于 `/tmp` 下的工作区或只读 spill_dir 仍可叠加可见，
    // 同时彻底隐藏宿主机 `/tmp` 中的其他文件。
    if config.isolate_tmp {
        if config.supports_tmpfs_size {
            args.extend([
                OsString::from("--size"),
                OsString::from(config.tmpfs_size_bytes.to_string()),
            ]);
        }
        args.extend([OsString::from("--tmpfs"), OsString::from("/tmp")]);
    }

    let ws_mount_flag = if config.read_only_workspace {
        "--ro-bind"
    } else {
        "--bind"
    };
    args.extend([
        OsString::from(ws_mount_flag),
        workspace_root.as_os_str().to_os_string(),
        workspace_root.as_os_str().to_os_string(),
    ]);

    if !config.read_only_workspace {
        for path in extra_writable {
            if config.isolate_tmp && path == Path::new("/tmp") {
                continue;
            }
            let os = path.as_os_str().to_os_string();
            args.extend([OsString::from("--bind"), os.clone(), os]);
        }

        // 在只读子路径叠加之前固定所有位于可写根目录内的父级挂载点（由浅入深排序）：
        // 1. 仅允许严格位于工作区或 extra_writable 内的路径作为 pin，绝不把外部只读路径升级为可写 `--bind`；
        // 2. 自动为每个受保护子路径（如 `.git/hooks`、`.git/info` 或更深层目录）固定所有可写祖先目录，
        //    确保 Linux VFS 对中间父目录执行 `rename` 返回 EBUSY，封堵重命名绕过。
        let mut effective_pins: Vec<PathBuf> = Vec::new();
        for pin in &config.protected_mountpoint_pins {
            if is_strictly_within_any_writable(
                pin,
                workspace_root,
                extra_writable,
                config.isolate_tmp,
            ) && !protected_read_only.contains(pin)
                && !effective_pins.contains(pin)
            {
                effective_pins.push(pin.clone());
            }
        }
        for ro_path in protected_read_only {
            let mut ancestor = ro_path.parent();
            while let Some(parent) = ancestor {
                if is_strictly_within_any_writable(
                    parent,
                    workspace_root,
                    extra_writable,
                    config.isolate_tmp,
                ) {
                    let parent_buf = parent.to_path_buf();
                    if !protected_read_only.contains(&parent_buf)
                        && !effective_pins.contains(&parent_buf)
                    {
                        effective_pins.push(parent_buf);
                    }
                    ancestor = parent.parent();
                } else {
                    break;
                }
            }
        }
        effective_pins.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });

        for pin in effective_pins {
            let os = pin.as_os_str().to_os_string();
            args.extend([OsString::from("--bind"), os.clone(), os]);
        }
    }

    for ro_path in protected_read_only {
        let os = ro_path.as_os_str().to_os_string();
        args.extend([OsString::from("--ro-bind"), os.clone(), os]);
    }

    // 敏感凭据与宿主运行时目录遮蔽放在所有读写/只读挂载之后，支持 `--size` 时附加内存限额。
    let mask_size_str = config.mask_tmpfs_size_bytes.to_string();
    for dir in denied_read_dirs {
        if config.supports_tmpfs_size {
            args.extend([OsString::from("--size"), OsString::from(&mask_size_str)]);
        }
        args.extend([OsString::from("--tmpfs"), dir.as_os_str().to_os_string()]);
    }
    for file in denied_read_files {
        args.extend([
            OsString::from("--ro-bind"),
            OsString::from("/dev/null"),
            file.as_os_str().to_os_string(),
        ]);
    }

    // 显式放行的只读路径若位于被 `--tmpfs` 遮蔽的敏感目录或 `/tmp` 内，在遮蔽之后叠加 `--ro-bind` 使其可见
    for allowed in &config.allow_read_paths {
        let under_masked_dir = denied_read_dirs.iter().any(|d| allowed.starts_with(d))
            || (config.isolate_tmp && allowed.starts_with("/tmp"));
        if under_masked_dir {
            let os = allowed.as_os_str().to_os_string();
            args.extend([OsString::from("--ro-bind"), os.clone(), os]);
        }
    }

    // 显式放行的宿主机 Unix Socket（置于遮蔽与隔离 `/tmp` 之后，确保即使位于 `/tmp` 或 `/run/user/$UID` 下也能连接；
    // 使用 `--ro-bind` 即可在 Linux 下执行 `connect()`，避免误将宿主机目录或文件暴露为可写挂载）。
    if !config.read_only_workspace {
        for sock in &config.allow_unix_sockets {
            let os = sock.as_os_str().to_os_string();
            args.extend([OsString::from("--ro-bind"), os.clone(), os]);
        }
    }

    // 域名白名单代理桥接 Unix Socket：
    // - `isolate_tmp == true` 时挂载到隔离 `/tmp/.medal-proxy.sock`；
    // - `isolate_tmp == false` 时沿用宿主机私有临时路径本身，避免多命令并发冲突或只读 `/tmp` 挂载失败。
    let proxy_uds_mount_target = host_proxy_uds.map(|proxy_sock| {
        if config.isolate_tmp {
            PathBuf::from(SANDBOX_PROXY_UDS_MOUNT_PATH)
        } else {
            proxy_sock.to_path_buf()
        }
    });
    if let (Some(proxy_sock), Some(mount_target)) =
        (host_proxy_uds, proxy_uds_mount_target.as_ref())
    {
        args.extend([
            OsString::from("--ro-bind"),
            proxy_sock.as_os_str().to_os_string(),
            mount_target.as_os_str().to_os_string(),
        ]);
    }

    let use_helper = config.builtin_helper_binary.as_ref().filter(|_| {
        host_proxy_uds.is_some() || (config.apply_seccomp && !config.blocked_syscalls.is_empty())
    });
    // 若内置自派发二进制恰好位于 `/tmp` 下，在 `--tmpfs /tmp` 之后重新只读绑定确保沙箱内可执行
    if let Some(helper_bin) = use_helper
        && config.isolate_tmp
        && helper_bin.starts_with("/tmp")
    {
        let os = helper_bin.as_os_str().to_os_string();
        args.extend([OsString::from("--ro-bind"), os.clone(), os]);
    }

    args.extend([OsString::from("--chdir"), cwd.as_os_str().to_os_string()]);

    for key in unset_env_keys {
        args.extend([OsString::from("--unsetenv"), OsString::from(key)]);
    }

    // 安全设计：不再通过 `--setenv K V` 传入 `spec.env`，避免敏感值出现在 `/proc/<pid>/cmdline`；
    // 环境变量在 `build_bwrap_command` 中经 `Command::env_clear().envs(&scrubbed)` 由 `bwrap` 直接继承。
    let (program, prog_args) = config
        .resource_limits
        .wrap_command(&spec.program, &spec.args);

    args.push(OsString::from("--"));
    if let Some(helper_bin) = use_helper {
        let plan = LinuxSandboxExecPlan {
            apply_landlock: false,
            apply_seccomp: config.apply_seccomp && !config.blocked_syscalls.is_empty(),
            seccomp_network_mode: SeccompNetworkMode::AllowAll,
            read_only_workspace: config.read_only_workspace,
            rw_paths: Vec::new(),
            ro_paths: Vec::new(),
            blocked_syscalls: config.blocked_syscalls.clone(),
            proxy_uds_path: proxy_uds_mount_target,
            inner_apply_only: host_proxy_uds.is_none(),
        };
        let helper_args = build_self_helper_args(&plan, &program, &prog_args)?;
        args.push(helper_bin.as_os_str().to_os_string());
        args.extend(helper_args);
    } else {
        args.push(OsString::from(program));
        for arg in prog_args {
            args.push(OsString::from(arg));
        }
    }

    Ok(args)
}

pub(super) fn is_strictly_within_any_writable(
    path: &Path,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    isolate_tmp: bool,
) -> bool {
    if path.starts_with(workspace_root) && path != workspace_root {
        return true;
    }
    extra_writable.iter().any(|root| {
        if isolate_tmp && root == Path::new("/tmp") {
            return false;
        }
        path.starts_with(root) && path != root
    })
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
pub(super) struct PreparedBwrapMounts {
    pub(super) existing_extra: Vec<PathBuf>,
    pub(super) existing_protected: Vec<PathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) effective_denied_reads: Vec<PathBuf>,
    pub(super) effective_cfg: BubblewrapConfig,
}

#[cfg(any(target_os = "linux", test))]
impl BubblewrapSandbox {
    #[cfg(test)]
    pub(super) fn prepare_bwrap_mounts(&self) -> Result<PreparedBwrapMounts, SandboxError> {
        let dummy = CommandSpec {
            program: String::new(),
            args: Vec::new(),
            cwd: self.guard.canonical_root().to_path_buf(),
            env: std::collections::BTreeMap::new(),
            timeout: std::time::Duration::from_secs(1),
            allow_network: false,
            bypass_sandbox: false,
            sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
        };
        self.prepare_bwrap_mounts_for_spec(&dummy)
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn prepare_bwrap_mounts_for_spec(
        &self,
        spec: &CommandSpec,
    ) -> Result<PreparedBwrapMounts, SandboxError> {
        let overrides = &spec.sandbox_overrides;
        if overrides.has_user_overrides() && self.config.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "per-command sandbox overrides are disabled in read-only workspace mode"
                    .to_owned(),
            });
        }
        let canon_ws = self.guard.canonical_root();
        let dot_git = canon_ws.join(".git");

        // Fail-Closed：在可写工作区下若 `.git`、`.medal` 或 `.medal.toml` 本身是符号链接，
        // Linux `bwrap` 挂载会跟随符号链接而无法阻止在工作区目录内 `unlink` 后重建伪造节点，因此直接拒绝执行。
        if !self.config.read_only_workspace {
            for rel in
                std::iter::once(PathBuf::from(".git")).chain(protected_workspace_control_subpaths())
            {
                let target = canon_ws.join(&rel);
                if is_symlink(&target) {
                    return Err(SandboxError::ExecutionFailed {
                        message: format!(
                            "refusing writable Bubblewrap execution because '{}' is a symbolic link (fail-closed)",
                            target.display()
                        ),
                    });
                }
            }
        }

        // 合并单次命令细粒度沙箱覆盖（经过同一套严格路径校验）
        let mut merged_extra = self.config.extra_writable_paths.clone();
        let mut merged_protected = self.config.protected_read_only_subpaths.clone();
        let mut effective_cfg = self.config.clone();
        let mut effective_denied_reads = self.config.denied_read_paths.clone();

        if !self.config.read_only_workspace {
            for raw in &overrides.extra_writable_paths {
                let norm = normalize_extra_writable_path(raw, canon_ws).ok_or_else(|| {
                    SandboxError::PathResolutionFailed {
                        path: raw.clone(),
                        message: "refusing unsafe per-command writable path".to_owned(),
                    }
                })?;
                if !merged_extra.contains(&norm) {
                    merged_extra.push(norm);
                }
            }
            for raw in &overrides.allow_unix_sockets {
                let expanded = expand_host_socket_paths(raw, canon_ws);
                if expanded.is_empty() {
                    return Err(SandboxError::PathResolutionFailed {
                        path: raw.clone(),
                        message: "refusing unsafe per-command Unix socket path".to_owned(),
                    });
                }
                let mut matched_real_socket = false;
                for sock in expanded {
                    if sock.starts_with(canon_ws) {
                        continue;
                    }
                    // 必须先校验目标真实为 Unix Domain Socket，再豁免 denied_reads，
                    // 防止传入 `~/.ssh` 或 `~/.medal/auth.json` 等非 socket 路径解除凭据遮蔽！
                    if !is_host_unix_socket(&sock) {
                        continue;
                    }
                    matched_real_socket = true;
                    effective_denied_reads.retain(|d| d != &sock);
                    if !effective_cfg.allow_unix_sockets.contains(&sock) {
                        effective_cfg.allow_unix_sockets.push(sock);
                    }
                }
                if !matched_real_socket {
                    return Err(SandboxError::PathResolutionFailed {
                        path: raw.clone(),
                        message: "per-command allow_unix_sockets path must be an existing host Unix domain socket".to_owned(),
                    });
                }
            }
            if overrides.allow_git_write
                && dot_git.is_dir()
                && !is_symlink(&dot_git)
                && resolve_git_worktree_info(canon_ws).is_none()
            {
                merged_protected.retain(|p| p != &dot_git);
                if !effective_cfg.protected_mountpoint_pins.contains(&dot_git) {
                    effective_cfg
                        .protected_mountpoint_pins
                        .push(dot_git.clone());
                }
                for rel in protected_git_subpaths(true) {
                    for sub in expand_protected_path(canon_ws, rel) {
                        if !merged_protected.contains(&sub) {
                            merged_protected.push(sub);
                        }
                    }
                }
            }
        }
        for raw in &overrides.allow_read_paths {
            let expanded = expand_allow_read_paths(raw, canon_ws);
            if expanded.is_empty() {
                return Err(SandboxError::PathResolutionFailed {
                    path: raw.clone(),
                    message: "refusing unsafe per-command allow-read path".to_owned(),
                });
            }
            for resolved in expanded {
                effective_denied_reads
                    .retain(|denied| !(*denied == resolved || denied.starts_with(&resolved)));
                if !effective_cfg.allow_read_paths.contains(&resolved) {
                    effective_cfg.allow_read_paths.push(resolved);
                }
            }
        }

        // bwrap 要求传入的 --bind / --ro-bind 源路径在宿主机真实存在，预先过滤缺失条目避免误失败
        let existing_extra: Vec<PathBuf> =
            merged_extra.into_iter().filter(|p| p.exists()).collect();
        let mut existing_protected: Vec<PathBuf> = merged_protected
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();
        // 过滤掉宿主机上尚不存在的 allow_read_paths，避免 bwrap --ro-bind 因 ENOENT 报错；
        // 对 allow_unix_sockets 额外要求宿主机节点真实为 Unix Domain Socket 且不位于工作区或受保护只读路径内。
        effective_cfg.allow_read_paths.retain(|p| p.exists());
        effective_cfg.allow_unix_sockets.retain(|p| {
            !p.starts_with(canon_ws)
                && !existing_protected
                    .iter()
                    .any(|prot| p == prot || p.starts_with(prot))
                && is_host_unix_socket(p)
        });
        effective_cfg.protected_mountpoint_pins.retain(|p| {
            p.is_dir()
                && !is_symlink(p)
                && is_strictly_within_any_writable(
                    p,
                    canon_ws,
                    &existing_extra,
                    self.config.isolate_tmp,
                )
        });

        // 收集所有需要执行 fail-closed 完整性校验的 Git 目录目标（覆盖标准 `.git` 与所有已 pin 的 Git 目录）。
        let mut git_dir_targets: Vec<PathBuf> = Vec::new();
        if dot_git.is_dir() && !is_symlink(&dot_git) {
            git_dir_targets.push(dot_git.clone());
        } else if dot_git.is_file() {
            if !existing_protected.contains(&dot_git) {
                existing_protected.push(dot_git.clone());
            }
            if let Some(wt) = resolve_git_worktree_info(canon_ws) {
                for git_target in std::iter::once(wt.gitdir).chain(wt.commondir) {
                    if !git_target.starts_with(canon_ws) {
                        // 外部 worktree gitdir/commondir 必须整目录只读且绝不进入 pins
                        effective_cfg
                            .protected_mountpoint_pins
                            .retain(|p| p != &git_target);
                        if git_target.exists() && !existing_protected.contains(&git_target) {
                            existing_protected.push(git_target);
                        }
                    } else if git_target.is_dir() && !git_dir_targets.contains(&git_target) {
                        git_dir_targets.push(git_target);
                    }
                }
            }
        }
        for pin in &effective_cfg.protected_mountpoint_pins {
            let has_protected_children = merged_protected
                .iter()
                .any(|p| p.starts_with(pin) && p != pin);
            if has_protected_children && !git_dir_targets.contains(pin) {
                git_dir_targets.push(pin.clone());
            }
        }

        // Fail-Closed：对每一个 Git 目录目标校验其受保护子路径（如 hooks/config/info）：
        // - 若子路径是符号链接（防 unlink + 重建绕过），回退保护整个 Git 目录；
        // - 可选的 `config.worktree` 仅在真实存在或 `.git/config` 启用 `extensions.worktreeConfig` 时
        //   视为必需项，避免标准 Git 仓库在 `--allow-git-write` 下被误锁死整个 `.git`。
        for git_dir in git_dir_targets {
            if is_symlink(&git_dir) {
                effective_cfg
                    .protected_mountpoint_pins
                    .retain(|p| p != &git_dir);
                for variant in expand_protected_path(canon_ws, git_dir) {
                    if variant.exists() && !existing_protected.contains(&variant) {
                        existing_protected.push(variant);
                    }
                }
                continue;
            }
            let worktree_cfg_path = git_dir.join("config.worktree");
            let worktree_cfg_required = crate::env::git_config_enables_worktree_config(&git_dir);
            let fail_closed_needed = merged_protected
                .iter()
                .filter(|p| p.starts_with(&git_dir) && *p != &git_dir)
                .any(|p| {
                    if is_symlink(p) {
                        return true;
                    }
                    if p.exists() {
                        return false;
                    }
                    if *p == worktree_cfg_path && !worktree_cfg_required {
                        return false;
                    }
                    true
                });
            if fail_closed_needed {
                effective_cfg
                    .protected_mountpoint_pins
                    .retain(|p| p != &git_dir);
                if !existing_protected.contains(&git_dir) {
                    existing_protected.push(git_dir);
                }
            }
        }

        Ok(PreparedBwrapMounts {
            existing_extra,
            existing_protected,
            effective_denied_reads,
            effective_cfg,
        })
    }
}

#[cfg(unix)]
pub(super) fn is_host_unix_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(not(unix))]
pub(super) fn is_host_unix_socket(_path: &Path) -> bool {
    false
}
