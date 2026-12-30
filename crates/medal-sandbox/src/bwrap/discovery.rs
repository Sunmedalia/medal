//! Linux Bubblewrap（`bwrap` / `medal-bwrap`）可执行文件发现、版本探测与运行态健康自检。

use std::path::{Path, PathBuf};

use medal_core::SandboxError;

use super::{BWRAP_PATH_ENV, MANAGED_BWRAP_FILENAME};

/// 解析到的 Linux Bubblewrap 可执行文件来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BwrapSource {
    /// 通过 `MEDAL_BWRAP_PATH` 环境变量显式指定。
    EnvOverride,
    /// 系统标准路径（`/usr/bin/bwrap` 或 `/bin/bwrap`）。
    System,
    /// 在 `PATH` 中发现的绝对目录二进制。
    Path,
    /// 与当前 `medal` 可执行文件同目录的托管静态二进制（`medal-bwrap` / `bwrap`）。
    BundledSibling,
    /// 用户状态目录 `<medal_home>/bin/medal-bwrap` 下的托管二进制。
    ManagedHome,
}

impl BwrapSource {
    /// 返回简短的人类可读来源标识。
    pub const fn label(self) -> &'static str {
        match self {
            Self::EnvOverride => "env:MEDAL_BWRAP_PATH",
            Self::System => "system",
            Self::Path => "PATH",
            Self::BundledSibling => "bundled sibling",
            Self::ManagedHome => "managed ~/.medal/bin",
        }
    }
}

/// 探测到的 Bubblewrap 可执行文件位置及其来源分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBwrap {
    /// 可执行文件完整路径。
    pub path: PathBuf,
    /// 解析命中的来源位置。
    pub source: BwrapSource,
}

/// 对已解析 Bubblewrap 二进制执行运行态自检后的健康状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BwrapHealth {
    /// 沙箱后端可正常创建挂载/PID/网络命名空间。
    Ready {
        /// 被检测的二进制信息。
        resolved: ResolvedBwrap,
        /// `bwrap --version` 输出（若可用）。
        version: Option<String>,
    },
    /// 二进制可执行，但内核限制了非特权 user namespace（例如 Ubuntu `AppArmor` 限制）。
    UsernsRestricted {
        /// 被检测的二进制信息。
        resolved: ResolvedBwrap,
        /// 沙箱探测子进程返回的错误输出。
        stderr: String,
        /// 内核 `apparmor_restrict_unprivileged_userns` 是否开启（为 `1`）。
        apparmor_restricted: bool,
    },
    /// 沙箱二进制执行失败或不支持当前平台。
    ExecutionFailed {
        /// 被检测的二进制信息。
        resolved: ResolvedBwrap,
        /// 失败原因详情。
        detail: String,
    },
}

/// 返回指定 `medal_home` 下托管静态 `medal-bwrap` 的默认安装路径。
pub fn managed_bwrap_path(medal_home: &Path) -> PathBuf {
    medal_home.join("bin").join(MANAGED_BWRAP_FILENAME)
}

/// 按固定优先级解析 Linux `bwrap` / `medal-bwrap` 可执行文件及来源。
///
/// 优先级顺序：
/// 1. `MEDAL_BWRAP_PATH`（若已设置且非空，必须指向可执行文件，否则立即报错不回退）；
/// 2. 系统路径 `/usr/bin/bwrap`、`/bin/bwrap`（在 Ubuntu 24.04+ `AppArmor` 下优先命中系统受信任白名单）；
/// 3. `PATH` 中绝对目录内的 `bwrap`；
/// 4. 与当前 `medal` 可执行文件同目录下的 `medal-bwrap` / `bwrap`；
/// 5. `~/.medal/bin/` 下的 `medal-bwrap` / `bwrap`；
/// 6. `PATH` 中绝对目录内的 `medal-bwrap`。
pub fn resolve_bwrap_binary() -> Result<Option<ResolvedBwrap>, SandboxError> {
    let env_override = std::env::var_os(BWRAP_PATH_ENV)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();

    let mut sibling_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent().filter(|p| p.is_absolute()) {
            sibling_dirs.push(dir.to_path_buf());
        }
        if let Ok(canon) = std::fs::canonicalize(&exe)
            && let Some(dir) = canon.parent().filter(|p| p.is_absolute())
            && !sibling_dirs.iter().any(|existing| existing == dir)
        {
            sibling_dirs.push(dir.to_path_buf());
        }
    }

    let managed_home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .map(|h| h.join(".medal"));

    resolve_bwrap_binary_from(
        env_override.as_deref(),
        &[Path::new("/usr/bin/bwrap"), Path::new("/bin/bwrap")],
        &path_dirs,
        &sibling_dirs,
        managed_home.as_deref(),
    )
}

/// 在常见系统路径、`PATH`、同级目录与 `~/.medal/bin` 中探测 `bwrap` / `medal-bwrap` 可执行文件。
pub fn find_bwrap_binary() -> Option<PathBuf> {
    resolve_bwrap_binary()
        .ok()
        .flatten()
        .map(|resolved| resolved.path)
}

pub(super) fn resolve_bwrap_binary_from(
    env_override: Option<&Path>,
    system_candidates: &[&Path],
    path_dirs: &[PathBuf],
    sibling_dirs: &[PathBuf],
    managed_home: Option<&Path>,
) -> Result<Option<ResolvedBwrap>, SandboxError> {
    if let Some(override_path) = env_override
        && !override_path.as_os_str().is_empty()
    {
        if is_executable_file(override_path) {
            return Ok(Some(ResolvedBwrap {
                path: override_path.to_path_buf(),
                source: BwrapSource::EnvOverride,
            }));
        }
        return Err(SandboxError::Unsupported {
            message: format!(
                "{BWRAP_PATH_ENV}='{}' does not point to an executable file",
                override_path.display()
            ),
        });
    }

    for candidate in system_candidates {
        if candidate.is_absolute() && is_executable_file(candidate) {
            return Ok(Some(ResolvedBwrap {
                path: candidate.to_path_buf(),
                source: BwrapSource::System,
            }));
        }
    }

    if let Some(found) = search_dirs_for_names(path_dirs, &["bwrap"]) {
        return Ok(Some(ResolvedBwrap {
            path: found,
            source: BwrapSource::Path,
        }));
    }

    if let Some(found) = search_dirs_for_names(sibling_dirs, &[MANAGED_BWRAP_FILENAME, "bwrap"]) {
        return Ok(Some(ResolvedBwrap {
            path: found,
            source: BwrapSource::BundledSibling,
        }));
    }

    if let Some(home) = managed_home.filter(|h| h.is_absolute()) {
        let managed_dir = [home.join("bin")];
        if let Some(found) = search_dirs_for_names(&managed_dir, &[MANAGED_BWRAP_FILENAME, "bwrap"])
        {
            return Ok(Some(ResolvedBwrap {
                path: found,
                source: BwrapSource::ManagedHome,
            }));
        }
    }

    if let Some(found) = search_dirs_for_names(path_dirs, &[MANAGED_BWRAP_FILENAME]) {
        return Ok(Some(ResolvedBwrap {
            path: found,
            source: BwrapSource::Path,
        }));
    }

    Ok(None)
}

fn search_dirs_for_names(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for name in names {
        for dir in dirs {
            if !dir.is_absolute() {
                continue;
            }
            let full = dir.join(name);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// 纯函数：解析 `bwrap --version` 输出，判断是否支持 `--size`（Bubblewrap >= 0.7.0）。
pub fn bwrap_version_supports_tmpfs_size(version_output: &str) -> Option<bool> {
    for token in version_output.split_whitespace() {
        let trimmed = token.trim_start_matches('v');
        let mut parts = trimmed.split('.');
        let major_str = parts.next()?;
        let Some(minor_raw) = parts.next() else {
            continue;
        };
        let minor_str: String = minor_raw.chars().take_while(char::is_ascii_digit).collect();
        if major_str.is_empty() || minor_str.is_empty() {
            continue;
        }
        if let (Ok(major), Ok(minor)) = (major_str.parse::<u32>(), minor_str.parse::<u32>()) {
            return Some((major, minor) >= (0, 7));
        }
    }
    None
}

/// 探测指定 `bwrap` 二进制是否支持 `--size` 选项（先解析 `--version`，无法解析时回退检查 `--help`）。
pub(crate) fn probe_bwrap_tmpfs_size_support(bwrap_path: &Path) -> Option<bool> {
    let version_out = std::process::Command::new(bwrap_path)
        .arg("--version")
        .output()
        .ok()?;
    if version_out.status.success() {
        let stdout = String::from_utf8_lossy(&version_out.stdout);
        if let Some(supported) = bwrap_version_supports_tmpfs_size(&stdout) {
            return Some(supported);
        }
        let stderr = String::from_utf8_lossy(&version_out.stderr);
        if let Some(supported) = bwrap_version_supports_tmpfs_size(&stderr) {
            return Some(supported);
        }
    }
    let help_out = std::process::Command::new(bwrap_path)
        .arg("--help")
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&help_out.stdout),
        String::from_utf8_lossy(&help_out.stderr)
    );
    if combined.trim().is_empty() {
        return None;
    }
    Some(combined.contains("--size"))
}

/// 探测已解析的 Bubblewrap 二进制版本与命名空间运行健康状态。
pub fn probe_bwrap_health(resolved: &ResolvedBwrap) -> BwrapHealth {
    #[cfg(target_os = "linux")]
    {
        let version = std::process::Command::new(&resolved.path)
            .arg("--version")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| {
                let txt = String::from_utf8_lossy(&out.stdout);
                txt.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_owned)
            });

        let apparmor_restricted =
            std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .is_ok_and(|raw| raw.trim() == "1");

        let try_size = version
            .as_deref()
            .and_then(bwrap_version_supports_tmpfs_size)
            .unwrap_or(true);

        let run_probe = |with_size: bool| {
            let mut cmd = std::process::Command::new(&resolved.path);
            cmd.args(["--ro-bind", "/", "/", "--dev", "/dev"]);
            if with_size {
                cmd.args(["--size", "65536", "--tmpfs", "/tmp"]);
            } else {
                cmd.args(["--tmpfs", "/tmp"]);
            }
            cmd.args([
                "--unshare-pid",
                "--proc",
                "/proc",
                "--unshare-ipc",
                "--unshare-uts",
                "--cap-drop",
                "ALL",
                "--die-with-parent",
                "--new-session",
                "--",
                "/bin/sh",
                "-c",
                "true",
            ]);
            cmd.output()
        };

        match run_probe(try_size) {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                if try_size
                    && !out.status.success()
                    && stderr.to_ascii_lowercase().contains("unknown option")
                    && stderr.contains("--size")
                {
                    match run_probe(false) {
                        Ok(retry_out) => classify_bwrap_probe_output(
                            resolved,
                            version,
                            retry_out.status.success(),
                            &String::from_utf8_lossy(&retry_out.stderr),
                            apparmor_restricted,
                        ),
                        Err(err) => BwrapHealth::ExecutionFailed {
                            resolved: resolved.clone(),
                            detail: format!(
                                "failed to invoke '{}': {err}",
                                resolved.path.display()
                            ),
                        },
                    }
                } else {
                    classify_bwrap_probe_output(
                        resolved,
                        version,
                        out.status.success(),
                        &stderr,
                        apparmor_restricted,
                    )
                }
            }
            Err(err) => BwrapHealth::ExecutionFailed {
                resolved: resolved.clone(),
                detail: format!("failed to invoke '{}': {err}", resolved.path.display()),
            },
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        BwrapHealth::ExecutionFailed {
            resolved: resolved.clone(),
            detail: format!(
                "Bubblewrap is only supported on Linux (current OS: {})",
                std::env::consts::OS
            ),
        }
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn classify_bwrap_probe_output(
    resolved: &ResolvedBwrap,
    version: Option<String>,
    success: bool,
    stderr: &str,
    apparmor_restricted: bool,
) -> BwrapHealth {
    if success {
        return BwrapHealth::Ready {
            resolved: resolved.clone(),
            version,
        };
    }

    let trimmed = stderr.trim();
    let lower = trimmed.to_ascii_lowercase();
    let looks_like_userns = lower.contains("user namespace")
        || lower.contains("userns")
        || lower.contains("namespace")
        || lower.contains("uid map")
        || lower.contains("setgroups")
        || lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("eperm")
        || lower.contains("eacces")
        || (apparmor_restricted && trimmed.is_empty());

    if looks_like_userns {
        return BwrapHealth::UsernsRestricted {
            resolved: resolved.clone(),
            stderr: if trimmed.is_empty() {
                "failed to create unprivileged user namespace".to_owned()
            } else {
                trimmed.to_owned()
            },
            apparmor_restricted,
        };
    }

    BwrapHealth::ExecutionFailed {
        resolved: resolved.clone(),
        detail: if trimmed.is_empty() {
            "sandbox probe exited with non-zero status".to_owned()
        } else {
            trimmed.to_owned()
        },
    }
}
