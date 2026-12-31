//! 沙箱敏感凭据路径拒读、Git Worktree 解析、受保护子路径与开发缓存目录探测。

use std::io::Read as _;
use std::path::{Path, PathBuf};

/// 默认拒绝沙箱子进程读取的宿主机 `$HOME` 相对敏感路径（目录或单文件）。
const DEFAULT_HOME_DENIED_READ_RELPATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker/config.json",
    ".netrc",
    ".medal/auth.json",
    ".medal/auth.json.bak",
    ".medal/trusted_projects.json",
    ".medal/sessions",
    ".medal/logs",
    ".config/gh/hosts.yml",
    ".config/gcloud",
    ".azure",
    ".git-credentials",
    ".pgpass",
    ".zsh_history",
    ".bash_history",
    ".claude",
    ".codex",
    "Library/Keychains",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
];

/// 解析工作区 `.git` 文件（Git worktree / submodule）后的目标路径信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitWorktreeInfo {
    /// 工作区根下的 `.git` 文件路径。
    pub(crate) dot_git_file: PathBuf,
    /// `gitdir:` 指向的规范化目录路径。
    pub(crate) gitdir: PathBuf,
    /// 若 `gitdir/commondir` 存在，解析后的公共 Git 目录路径（存放共享 `hooks`/`config`）。
    pub(crate) commondir: Option<PathBuf>,
}

/// 当 `allow_git_write == true` 时在 Git 目录内强制保持只读保护的相对子路径集合。
///
/// 使用整个 `info` 目录（`git commit`/`checkout` 不会写入 `.git/info`）替代可能缺失的 `info/attributes`。
pub(crate) const PROTECTED_GIT_SUBPATH_RELS: &[&str] =
    &["hooks", "config", "config.worktree", "info"];

/// 工作区内始终强制只读保护的 Agent 控制目录与项目配置文件（对应 Codex 的 `.codex` / `.agents`）。
pub fn protected_workspace_control_subpaths() -> Vec<PathBuf> {
    vec![PathBuf::from(".medal"), PathBuf::from(".medal.toml")]
}

/// 根据 `allow_git_write` 返回工作区内默认需要保持 OS 级只读保护的子路径集合
/// （涵盖 Git 元数据/hooks 及 `.medal` / `.medal.toml` 控制面）。
pub fn default_protected_workspace_subpaths(allow_git_write: bool) -> Vec<PathBuf> {
    let mut out = protected_git_subpaths(allow_git_write);
    out.extend(protected_workspace_control_subpaths());
    out
}

/// 根据 `allow_git_write` 返回工作区内需要保持只读保护的 Git 子路径集合。
///
/// - `false`（默认）：保护整个 `.git` 目录；
/// - `true`：允许写入 `.git` 元数据以支持 `git commit`/`checkout`，但强制保留
///   `.git/hooks`、`.git/config`、`.git/config.worktree` 与 `.git/info` 只读。
pub fn protected_git_subpaths(allow_git_write: bool) -> Vec<PathBuf> {
    if allow_git_write {
        PROTECTED_GIT_SUBPATH_RELS
            .iter()
            .map(|rel| PathBuf::from(".git").join(rel))
            .collect()
    } else {
        vec![PathBuf::from(".git")]
    }
}

/// 判断路径本身是否为符号链接（不跟随链接目标）。
pub(crate) fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// 展开受保护路径：在返回 `canonicalize_or_parent` 目标的同时，若未解引用的 `canon_ws.join(raw)`
/// 与规范化目标不同（例如存在符号链接 `.git` 或 `.git/hooks`），同时保留未解引用路径防替换绕过。
pub(crate) fn expand_protected_path(canon_ws: &Path, raw: PathBuf) -> Vec<PathBuf> {
    let joined = if raw.is_absolute() {
        raw
    } else {
        canon_ws.join(raw)
    };
    let resolved = canonicalize_or_parent(&joined);
    if joined == resolved {
        vec![resolved]
    } else {
        vec![joined, resolved]
    }
}

/// 检查 Git 目录的 `config` 文件是否启用了 `extensions.worktreeConfig`。
///
/// 仅当 `config.worktree` 文件本身存在或 `extensions.worktreeConfig` 为真时，
/// Linux `bwrap` 才需要将其视为必需的只读挂载点。
#[cfg(any(target_os = "linux", test))]
pub(crate) fn git_config_enables_worktree_config(git_dir: &Path) -> bool {
    let config_path = git_dir.join("config");
    let Ok(file) = std::fs::File::open(config_path) else {
        return false;
    };
    let mut raw = String::new();
    if file.take(256 * 1024).read_to_string(&mut raw).is_err() {
        return false;
    }

    let mut in_extensions = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                let header = rest[..end].trim();
                in_extensions = header.eq_ignore_ascii_case("extensions");
            }
            continue;
        }
        if !in_extensions {
            continue;
        }
        let no_comment = trimmed.split(['#', ';']).next().map_or("", str::trim);
        if let Some((key, value)) = no_comment.split_once('=') {
            if key.trim().eq_ignore_ascii_case("worktreeconfig") {
                let v = value.trim().trim_matches('"');
                return v.eq_ignore_ascii_case("true")
                    || v.eq_ignore_ascii_case("yes")
                    || v.eq_ignore_ascii_case("on")
                    || v == "1";
            }
        } else if no_comment.eq_ignore_ascii_case("worktreeconfig") {
            // Git INI 中无 `=` 的布尔键隐式视为 true
            return true;
        }
    }
    false
}

/// 若工作区根下的 `.git` 是一个普通文件（或指向普通文件的软链接，如 Git worktree / submodule），
/// 解析其 `gitdir:` 及关联的 `commondir`，供 Linux `bwrap` 与 macOS Seatbelt 同步保护指向的真实 Git 目录。
pub(crate) fn resolve_git_worktree_info(workspace_root: &Path) -> Option<GitWorktreeInfo> {
    let dot_git = workspace_root.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let file = std::fs::File::open(&dot_git).ok()?;
    let mut raw = String::new();
    let _ = file.take(8192).read_to_string(&mut raw).ok()?;
    let gitdir_line = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?;
    let raw_gitdir = PathBuf::from(gitdir_line.trim());
    if raw_gitdir.as_os_str().is_empty() {
        return None;
    }
    let joined_gitdir = if raw_gitdir.is_absolute() {
        raw_gitdir
    } else {
        workspace_root.join(raw_gitdir)
    };
    let gitdir = canonicalize_or_parent(&joined_gitdir);

    let commondir = resolve_git_commondir(&gitdir);

    Some(GitWorktreeInfo {
        dot_git_file: canonicalize_or_parent(&dot_git),
        gitdir,
        commondir,
    })
}

fn resolve_git_commondir(gitdir: &Path) -> Option<PathBuf> {
    let common_file = gitdir.join("commondir");
    let meta = std::fs::symlink_metadata(&common_file).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let file = std::fs::File::open(&common_file).ok()?;
    let mut raw = String::new();
    let _ = file.take(4096).read_to_string(&mut raw).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_common = PathBuf::from(trimmed);
    let joined = if raw_common.is_absolute() {
        raw_common
    } else {
        gitdir.join(raw_common)
    };
    let resolved = canonicalize_or_parent(&joined);
    (resolved != gitdir).then_some(resolved)
}

/// 收集默认应拒绝沙箱子进程读取的宿主机敏感凭据路径（含环境变量重定向的凭据位置），
/// 并自动排除与工作区重叠的条目。
pub fn default_denied_read_paths(workspace_root: &Path) -> Vec<PathBuf> {
    let canon_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut out = current_absolute_home()
        .map(|home| default_denied_read_paths_for_home(&home, workspace_root))
        .unwrap_or_default();

    let mut env_candidates = Vec::new();
    if let Some(cargo_home) = env_abs_path("CARGO_HOME") {
        env_candidates.push(cargo_home.join("credentials"));
        env_candidates.push(cargo_home.join("credentials.toml"));
    }
    if let Some(xdg_cfg) = env_abs_path("XDG_CONFIG_HOME") {
        env_candidates.push(xdg_cfg.join("gh").join("hosts.yml"));
        env_candidates.push(xdg_cfg.join("gcloud"));
    }
    for single_var in [
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CONFIG_FILE",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GNUPGHOME",
        "NPM_CONFIG_USERCONFIG",
        "CLOUDSDK_CONFIG",
        "AZURE_CONFIG_DIR",
        "PGPASSFILE",
        "HISTFILE",
    ] {
        if let Some(p) = env_abs_path(single_var) {
            env_candidates.push(p);
        }
    }
    if let Some(docker_cfg) = env_abs_path("DOCKER_CONFIG") {
        env_candidates.push(docker_cfg.join("config.json"));
    }
    if let Some(kubeconfig) = std::env::var_os("KUBECONFIG") {
        for p in std::env::split_paths(&kubeconfig) {
            if p.is_absolute() {
                env_candidates.push(p);
            }
        }
    }

    for candidate in env_candidates {
        let resolved = canonicalize_or_parent(&candidate);
        if overlaps_workspace(&resolved, &canon_ws) || overlaps_workspace(&candidate, &canon_ws) {
            continue;
        }
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

/// 纯逻辑版本：基于指定 `home` 与 `workspace_root` 生成拒绝读取路径清单（便于离线单测）。
pub fn default_denied_read_paths_for_home(home: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    if !home.is_absolute() {
        return Vec::new();
    }
    let canon_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let resolved_home = canonicalize_or_parent(home);
    let mut out = Vec::new();

    for rel in DEFAULT_HOME_DENIED_READ_RELPATHS {
        let candidate = resolved_home.join(rel);
        let resolved = canonicalize_or_parent(&candidate);
        if overlaps_workspace(&resolved, &canon_ws) || overlaps_workspace(&candidate, &canon_ws) {
            continue;
        }
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }

    // 扫描 `~/.medal/auth.json.bak*` 备份凭据文件一并拒读，防止旧密钥备份泄露
    let medal_dir = resolved_home.join(".medal");
    if let Ok(entries) = std::fs::read_dir(&medal_dir) {
        let mut bak_paths = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with("auth.json.bak")
            {
                bak_paths.push(entry.path());
            }
        }
        bak_paths.sort();
        for candidate in bak_paths {
            let resolved = canonicalize_or_parent(&candidate);
            if overlaps_workspace(&resolved, &canon_ws) || overlaps_workspace(&candidate, &canon_ws)
            {
                continue;
            }
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
    }
    out
}

/// 探测宿主机上真实存在的常见开发工具链缓存子目录（用于按需开放写入，避免沙箱卡死 `cargo`/`go`/`npm`）。
///
/// 安全约束：绝不返回根目录 `/`、`$HOME`、整个 `~/.cache` 或整个 `~/Library/Caches`，
/// 仅精确开放特定研发工具链缓存子目录（如 `~/.cargo/{registry,git}`、`go-build`、`pip`、`uv`、`sccache`、`pnpm`、`yarn`、`~/.npm`）。
pub fn default_dev_cache_paths() -> Vec<PathBuf> {
    let home = current_absolute_home();
    let mut candidates = Vec::new();

    // Cargo 仅放开 registry 与 git 缓存子目录，绝不放开 ~/.cargo 根目录（防改 config/credentials）
    if let Some(cargo_home) =
        env_abs_path("CARGO_HOME").or_else(|| home.as_ref().map(|h| h.join(".cargo")))
    {
        candidates.push(cargo_home.join("registry"));
        candidates.push(cargo_home.join("git"));
    }

    // Go 构建与模块缓存
    if let Some(go_cache) = env_abs_path("GOCACHE") {
        candidates.push(go_cache);
    }
    if let Some(go_mod_cache) = env_abs_path("GOMODCACHE") {
        candidates.push(go_mod_cache);
    } else if let Some(gopath) = env_abs_path("GOPATH") {
        candidates.push(gopath.join("pkg").join("mod"));
    }

    // 仅放开特定工具链缓存子目录，避免把整个 `~/.cache` 或 `~/Library/Caches` 暴露给子进程
    let xdg_base =
        env_abs_path("XDG_CACHE_HOME").or_else(|| home.as_ref().map(|h| h.join(".cache")));
    if let Some(ref cache_root) = xdg_base {
        for sub in [
            "go-build",
            "pip",
            "uv",
            "sccache",
            "ccache",
            "pnpm",
            "yarn",
            "bazel",
            "ms-playwright",
            "deno",
            "huggingface",
        ] {
            candidates.push(cache_root.join(sub));
        }
    }
    if let Some(ref h) = home {
        // Java / Kotlin / Bun 独立构建与依赖缓存子目录（不开放 ~/.m2 或 ~/.gradle 根目录以保护 settings.xml / gradle.properties）
        candidates.push(h.join(".m2").join("repository"));
        candidates.push(h.join(".gradle").join("caches"));
        candidates.push(h.join(".bun").join("install").join("cache"));
    }
    #[cfg(target_os = "macos")]
    if let Some(ref h) = home {
        let mac_caches = h.join("Library").join("Caches");
        for sub in [
            "go-build",
            "pip",
            "uv",
            "sccache",
            "ccache",
            "pnpm",
            "Yarn",
            "Homebrew",
            "ms-playwright",
            "deno",
        ] {
            candidates.push(mac_caches.join(sub));
        }
    }
    if let Some(npm_cache) =
        env_abs_path("NPM_CONFIG_CACHE").or_else(|| home.as_ref().map(|h| h.join(".npm")))
    {
        candidates.push(npm_cache);
    }
    if let Some(pip_cache) = env_abs_path("PIP_CACHE_DIR") {
        candidates.push(pip_cache);
    }
    if let Some(uv_cache) = env_abs_path("UV_CACHE_DIR") {
        candidates.push(uv_cache);
    }

    let canon_home = home.as_deref().map(canonicalize_or_parent);
    let mut out = Vec::new();
    for path in candidates {
        if !path.is_dir() {
            continue;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path);
        if canon.parent().is_none() {
            continue;
        }
        if canon_home.as_deref() == Some(canon.as_path()) {
            continue;
        }
        if !out.contains(&canon) {
            out.push(canon);
        }
    }
    out
}

/// 规范化用户配置的额外可写目录：展开 `~/`、相对路径基于 `workspace_root` 解析，
/// 并拒绝文件系统根 `/`、`$HOME` 本身以及 `$HOME` 的任意祖先目录（如 `/Users`、`/home`）。
pub fn normalize_extra_writable_path(raw: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let home = current_absolute_home();
    let expanded = expand_user_or_workspace_path(raw, workspace_root, home.as_deref())?;
    let canon_home = home.as_deref().map(canonicalize_or_parent);
    let resolved = canonicalize_or_parent(&expanded);
    if is_root_or_home_ancestor(&resolved, canon_home.as_deref()) {
        return None;
    }
    Some(resolved)
}

/// 规范化并展开用户显式放行的只读豁免路径（如 `~/.kube`、`~/.ssh/config`）：
/// 展开 `~/` 并拒绝 `/`、`$HOME` 及其祖先目录；若目标本身为符号链接，同时返回规范父目录拼接的未解引用路径
/// 与最终解引用目标路径，确保 Seatbelt 与 `bwrap` 对受拒读目录内的软链接豁免也能正确命中。
pub fn expand_allow_read_paths(raw: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    expand_host_override_paths(raw, workspace_root)
}

/// 规范化并展开用户显式放行的宿主机 Unix Socket 路径（如 `/var/run/docker.sock`、`~/.orbstack/run/docker.sock`）：
/// 展开 `~/` 并拒绝 `/`、`$HOME` 及其祖先目录；若路径本身或其父目录包含符号链接（如 macOS `/var` -> `/private/var`
/// 以及 `/var/run/docker.sock` -> `~/.docker/run/docker.sock`），同时返回规范父路径与最终解引用目标路径，
/// 确保 macOS Seatbelt `(literal ...)` 与 Linux `bwrap` 均能精确命中。
pub fn expand_host_socket_paths(raw: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    expand_host_override_paths(raw, workspace_root)
}

fn expand_host_override_paths(raw: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    let home = current_absolute_home();
    let Some(expanded) = expand_user_or_workspace_path(raw, workspace_root, home.as_deref()) else {
        return Vec::new();
    };
    let canon_home = home.as_deref().map(canonicalize_or_parent);
    let resolved = canonicalize_or_parent(&expanded);
    // 若最终解析目标命中 `/`、`$HOME` 或 `$HOME` 祖先，直接拒绝整条路径，绝不保留指向危险目标的未解引用路径。
    if is_root_or_home_ancestor(&resolved, canon_home.as_deref()) {
        return Vec::new();
    }

    let mut out = Vec::new();
    // 保留仅规范化父目录后的字面路径（处理 `/var/run/docker.sock` -> `/private/var/run/docker.sock`
    // 以及敏感拒读目录内的软链接，如 `~/.ssh/config -> ~/.dotfiles/ssh/config`）
    if let (Some(parent), Some(name)) = (expanded.parent(), expanded.file_name()) {
        let unfollowed = canonicalize_or_parent(parent).join(name);
        if !is_root_or_home_ancestor(&unfollowed, canon_home.as_deref()) {
            out.push(unfollowed);
        }
    }
    if !out.contains(&resolved) {
        out.push(resolved);
    }
    out
}

fn expand_user_or_workspace_path(
    raw: &Path,
    workspace_root: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if raw.as_os_str().is_empty()
        || raw
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    if let Some(raw_str) = raw.to_str() {
        if raw_str == "~" {
            return None;
        } else if let Some(rest) = raw_str.strip_prefix("~/") {
            let rest_path = Path::new(rest);
            if rest.is_empty()
                || rest_path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return None;
            }
            return Some(home?.join(rest_path));
        }
    }
    if raw.is_absolute() {
        Some(raw.to_path_buf())
    } else {
        Some(workspace_root.join(raw))
    }
}

fn lexically_normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn is_root_or_home_ancestor(path: &Path, canon_home: Option<&Path>) -> bool {
    path.parent().is_none() || canon_home.is_some_and(|h| h == path || h.starts_with(path))
}

fn current_absolute_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn env_abs_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn overlaps_workspace(path: &Path, canon_workspace: &Path) -> bool {
    path.starts_with(canon_workspace) || canon_workspace.starts_with(path)
}

/// 尽量规范化目标路径；若路径尚不存在则先做词法归一化并规范化最近的已存在祖先再回拼尾部，
/// 确保 macOS `/var` -> `/private/var` 等符号链接前缀与含 `..` 的不存在路径均被安全规范化。
pub(crate) fn canonicalize_or_parent(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let normalized = lexically_normalize_path(path);
    if let Ok(canon) = std::fs::canonicalize(&normalized) {
        return canon;
    }
    let mut cursor = normalized.clone();
    let mut trailing = Vec::new();
    while let Some(name) = cursor.file_name() {
        trailing.push(name.to_os_string());
        if !cursor.pop() {
            return normalized;
        }
        if let Ok(mut canon) = std::fs::canonicalize(&cursor) {
            for seg in trailing.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
    }
    normalized
}
