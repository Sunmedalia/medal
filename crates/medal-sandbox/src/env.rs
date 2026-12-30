//! 沙箱环境变量脱敏、敏感凭据路径拒读、Git Worktree 解析与开发缓存目录探测（100% 安全 Rust，零 `unsafe`）。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// 默认在沙箱子进程中清洗的常见密钥/凭据/代理套接字环境变量名。
pub const DEFAULT_SCRUBBED_ENV_VARS: &[&str] = &[
    // LLM 提供商与本工具密钥
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENAI_ADMIN_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_API_TOKEN",
    "XAI_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "COHERE_API_KEY",
    "PERPLEXITY_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "CEREBRAS_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "MEDAL_API_KEY",
    // 云厂商、代码托管、数据库与包仓库凭据
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "NODE_AUTH_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_API_TOKEN",
    "DOCKER_PASSWORD",
    "HUGGING_FACE_HUB_TOKEN",
    "HF_TOKEN",
    "DATABASE_URL",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "PGPASSWORD",
    "MYSQL_PWD",
    "NPM_CONFIG__AUTHTOKEN",
    "REDIS_URL",
    "POSTGRES_URL",
    // 本机凭据代理套接字（防止沙箱子进程借 SSH/GPG agent 越权签名或登录）
    "SSH_AUTH_SOCK",
    "GPG_AGENT_INFO",
];

/// 按后缀保守识别的敏感密钥变量尾缀（覆盖 `*_TOKEN`、`*_PASSWORD`、`*_PRIVATE_KEY`、`*_SECRET`、`*_ACCESS_KEY` 等）。
const DEFAULT_SCRUBBED_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_SECRET",
    "_SECRET_KEY",
    "_ACCESS_KEY",
    "_SECRET_ACCESS_KEY",
    "_TOKEN",
    "_PASSWORD",
    "_PRIVATE_KEY",
];

/// 当 `allow_network == false` 时需要剥离的代理环境变量（防通过本机 Loopback 代理逃逸联网）。
const PROXY_ENV_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SOCKS_PROXY",
];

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

/// 控制沙箱子进程环境变量脱敏行为的策略配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxEnvPolicy {
    /// 是否默认移除常见密钥环境变量（默认 `true`）。
    pub scrub_secrets: bool,
    /// 显式保留透传给子进程的环境变量名白名单（优先级高于脱敏规则，但不绕过无网模式下的代理剥离）。
    pub pass_through: Vec<String>,
    /// 额外要求移除的环境变量名（如当前会话自定义网关使用的 `api_key_env`）。
    pub extra_scrub: Vec<String>,
}

impl Default for SandboxEnvPolicy {
    fn default() -> Self {
        Self {
            scrub_secrets: true,
            pass_through: Vec::new(),
            extra_scrub: Vec::new(),
        }
    }
}

impl SandboxEnvPolicy {
    /// 禁用所有环境变量脱敏（仅在显式配置或特殊测试场景下使用）。
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            scrub_secrets: false,
            pass_through: Vec::new(),
            extra_scrub: Vec::new(),
        }
    }
}

/// 纯函数：判断指定环境变量名在当前 [`SandboxEnvPolicy`] 与显式注入表下是否应被移除。
pub fn should_scrub_env_var(
    key: &str,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
) -> bool {
    should_scrub_env_var_for_network(key, policy, explicit_env, true)
}

/// 同 [`should_scrub_env_var`]，并在 `allow_network == false` 时额外移除代理环境变量，
/// 防止本机 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`SOCKS_PROXY` 结合 Loopback 放行绕过无网沙箱。
///
/// 优先级顺序：
/// 1. 单次命令显式注入的 `explicit_env` 优先放行；
/// 2. 无网模式（`allow_network == false`）下的代理变量强制剥离（不可被全局 `pass_through` 绕过）；
/// 3. 全局 `policy.pass_through` 白名单；
/// 4. `policy.extra_scrub` 与默认密钥/后缀脱敏规则。
pub fn should_scrub_env_var_for_network(
    key: &str,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> bool {
    if explicit_env.contains_key(key) {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    if !allow_network && PROXY_ENV_VARS.contains(&upper.as_str()) {
        return true;
    }
    if policy.pass_through.iter().any(|allowed| allowed == key) {
        return false;
    }
    // 即使关闭 `scrub_secrets`，仍严格尊重用户/会话显式传入的 `extra_scrub`（如当前活跃的 `api_key_env`）
    if policy
        .extra_scrub
        .iter()
        .any(|extra| extra == key || extra.eq_ignore_ascii_case(key))
    {
        return true;
    }
    if !policy.scrub_secrets {
        return false;
    }
    if DEFAULT_SCRUBBED_ENV_VARS.contains(&upper.as_str()) {
        return true;
    }
    DEFAULT_SCRUBBED_ENV_SUFFIXES
        .iter()
        .any(|suffix| upper.ends_with(suffix))
}

/// 纯函数：从给定的环境变量名迭代器中筛选出应移除的变量列表（字典序去重）。
pub fn collect_scrubbed_env_keys_from_iter<'a>(
    keys: impl IntoIterator<Item = &'a str>,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
) -> Vec<String> {
    collect_scrubbed_env_keys_from_iter_for_network(keys, policy, explicit_env, true)
}

/// 同 [`collect_scrubbed_env_keys_from_iter`]，并结合 `allow_network` 决定是否移除代理变量。
pub fn collect_scrubbed_env_keys_from_iter_for_network<'a>(
    keys: impl IntoIterator<Item = &'a str>,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> Vec<String> {
    let mut removed = BTreeSet::new();
    for key in keys {
        if should_scrub_env_var_for_network(key, policy, explicit_env, allow_network) {
            removed.insert(key.to_owned());
        }
    }
    removed.into_iter().collect()
}

/// 扫描当前进程环境，收集按 [`SandboxEnvPolicy`] 应从沙箱子进程移除的敏感变量名。
pub fn collect_current_scrubbed_env_keys(
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
) -> Vec<String> {
    collect_current_scrubbed_env_keys_for_network(policy, explicit_env, true)
}

/// 同 [`collect_current_scrubbed_env_keys`]，并在 `allow_network == false` 时附加代理环境变量。
pub fn collect_current_scrubbed_env_keys_for_network(
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> Vec<String> {
    let current_keys: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .collect();
    let key_refs: Vec<&str> = current_keys.iter().map(String::as_str).collect();
    let mut removed: BTreeSet<String> = collect_scrubbed_env_keys_from_iter_for_network(
        key_refs,
        policy,
        explicit_env,
        allow_network,
    )
    .into_iter()
    .collect();
    // 即使当前进程未设置某静态/额外/代理变量，也在 Command 上防御性移除。
    if policy.scrub_secrets {
        for &static_key in DEFAULT_SCRUBBED_ENV_VARS {
            if should_scrub_env_var_for_network(static_key, policy, explicit_env, allow_network) {
                removed.insert(static_key.to_owned());
            }
        }
    }
    if !allow_network {
        for &proxy_key in PROXY_ENV_VARS {
            if should_scrub_env_var_for_network(proxy_key, policy, explicit_env, false) {
                removed.insert(proxy_key.to_owned());
            }
            let lower = proxy_key.to_ascii_lowercase();
            if should_scrub_env_var_for_network(&lower, policy, explicit_env, false) {
                removed.insert(lower);
            }
        }
    }
    for extra in &policy.extra_scrub {
        if should_scrub_env_var_for_network(extra, policy, explicit_env, allow_network) {
            removed.insert(extra.clone());
        }
    }
    removed.into_iter().collect()
}

/// 纯函数：基于给定的宿主环境键值集合构造脱敏后的子进程环境表（供 `Command::env_clear().envs(...)` 使用，
/// 避免把敏感环境值拼进 `bwrap --setenv` CLI 参数而泄露到 `/proc/<pid>/cmdline`）。
pub(crate) fn build_scrubbed_env_from_iter(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> Vec<(OsString, OsString)> {
    let mut out = Vec::new();
    for (k, v) in inherited {
        if let Some(key_str) = k.to_str() {
            if explicit_env.contains_key(key_str) {
                continue;
            }
            if should_scrub_env_var_for_network(key_str, policy, explicit_env, allow_network) {
                continue;
            }
        }
        out.push((k, v));
    }
    for (k, v) in explicit_env {
        out.push((OsString::from(k), OsString::from(v)));
    }
    out
}

/// 清空 `cmd` 继承环境并仅注入经脱敏后的宿主环境与 `explicit_env`。
pub(crate) fn apply_scrubbed_env_clear_for_network(
    cmd: &mut tokio::process::Command,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) {
    let scrubbed =
        build_scrubbed_env_from_iter(std::env::vars_os(), policy, explicit_env, allow_network);
    cmd.env_clear();
    cmd.envs(scrubbed);
}

/// 将 [`SandboxEnvPolicy`] 应用到即将启动的子进程 [`tokio::process::Command`]，
/// 先移除敏感继承变量，再应用 `explicit_env`。
pub fn apply_env_policy(
    cmd: &mut tokio::process::Command,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
) {
    apply_env_policy_for_network(cmd, policy, explicit_env, true);
}

/// 同 [`apply_env_policy`]，在 `allow_network == false` 时一并剥离代理环境变量。
pub fn apply_env_policy_for_network(
    cmd: &mut tokio::process::Command,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) {
    for key in collect_current_scrubbed_env_keys_for_network(policy, explicit_env, allow_network) {
        cmd.env_remove(key);
    }
    cmd.envs(explicit_env);
}

/// 当 `allow_git_write == true` 时在 Git 目录内强制保持只读保护的相对子路径集合。
///
/// 使用整个 `info` 目录（`git commit`/`checkout` 不会写入 `.git/info`）替代可能缺失的 `info/attributes`。
pub(crate) const PROTECTED_GIT_SUBPATH_RELS: &[&str] =
    &["hooks", "config", "config.worktree", "info"];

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
        for sub in ["go-build", "pip", "uv", "sccache", "pnpm", "yarn"] {
            candidates.push(cache_root.join(sub));
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(ref h) = home {
        let mac_caches = h.join("Library").join("Caches");
        for sub in [
            "go-build", "pip", "uv", "sccache", "pnpm", "Yarn", "Homebrew",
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
/// 并拒绝文件系统根 `/` 或 `$HOME` 本身。
pub fn normalize_extra_writable_path(raw: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let home = current_absolute_home();
    let expanded = if let Some(raw_str) = raw.to_str() {
        if raw_str == "~" {
            return None;
        } else if let Some(rest) = raw_str.strip_prefix("~/") {
            home.as_ref()?.join(rest)
        } else if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            workspace_root.join(raw)
        }
    } else if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        workspace_root.join(raw)
    };

    let resolved = canonicalize_or_parent(&expanded);
    resolved.parent()?;
    if let Some(h) = home.as_deref().map(canonicalize_or_parent)
        && resolved == h
    {
        return None;
    }
    Some(resolved)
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

/// 尽量规范化目标路径；若路径尚不存在则规范化最近的已存在祖先并回拼尾部，
/// 确保 macOS `/var` -> `/private/var` 等符号链接前缀能被 SBPL 精确命中。
pub(crate) fn canonicalize_or_parent(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut cursor = path.to_path_buf();
    let mut trailing = Vec::new();
    while let Some(name) = cursor.file_name() {
        trailing.push(name.to_os_string());
        if !cursor.pop() {
            return path.to_path_buf();
        }
        if let Ok(mut canon) = std::fs::canonicalize(&cursor) {
            for seg in trailing.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_policy_scrubs_secrets_respects_pass_through_and_explicit_env() {
        let policy = SandboxEnvPolicy {
            scrub_secrets: true,
            pass_through: vec!["GITHUB_TOKEN".to_owned()],
            extra_scrub: vec!["MY_GATEWAY_CRED".to_owned()],
        };
        let mut explicit = BTreeMap::new();
        explicit.insert("OPENAI_API_KEY".to_owned(), "scoped-test".to_owned());

        let removed = collect_scrubbed_env_keys_from_iter(
            [
                "PATH",
                "HOME",
                "ANTHROPIC_API_KEY",
                "OPENAI_API_KEY",
                "GITHUB_TOKEN",
                "CUSTOM_PROVIDER_API_KEY",
                "STRIPE_SECRET_KEY",
                "MY_GATEWAY_CRED",
                "CARGO_TARGET_DIR",
                "SSH_AUTH_SOCK",
                "GPG_AGENT_INFO",
                "DATABASE_URL",
                "CARGO_REGISTRIES_INTERNAL_TOKEN",
                "DB_PASSWORD",
                "RSA_PRIVATE_KEY",
            ],
            &policy,
            &explicit,
        );
        assert_eq!(
            removed,
            vec![
                "ANTHROPIC_API_KEY".to_owned(),
                "CARGO_REGISTRIES_INTERNAL_TOKEN".to_owned(),
                "CUSTOM_PROVIDER_API_KEY".to_owned(),
                "DATABASE_URL".to_owned(),
                "DB_PASSWORD".to_owned(),
                "GPG_AGENT_INFO".to_owned(),
                "MY_GATEWAY_CRED".to_owned(),
                "RSA_PRIVATE_KEY".to_owned(),
                "SSH_AUTH_SOCK".to_owned(),
                "STRIPE_SECRET_KEY".to_owned(),
            ]
        );

        let disabled = SandboxEnvPolicy::disabled();
        let none_removed = collect_scrubbed_env_keys_from_iter(
            [
                "ANTHROPIC_API_KEY",
                "AWS_SECRET_ACCESS_KEY",
                "SSH_AUTH_SOCK",
            ],
            &disabled,
            &BTreeMap::new(),
        );
        assert_eq!(none_removed, [] as [String; 0]);
    }

    #[test]
    fn offline_proxy_scrubbing_cannot_be_bypassed_by_pass_through() {
        let policy = SandboxEnvPolicy {
            scrub_secrets: true,
            pass_through: vec![
                "HTTP_PROXY".to_owned(),
                "SOCKS_PROXY".to_owned(),
                "ALL_PROXY".to_owned(),
                "GITHUB_TOKEN".to_owned(),
            ],
            extra_scrub: Vec::new(),
        };
        let removed_offline = collect_scrubbed_env_keys_from_iter_for_network(
            [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "SOCKS_PROXY",
                "ALL_PROXY",
                "GITHUB_TOKEN",
                "PATH",
            ],
            &policy,
            &BTreeMap::new(),
            false,
        );
        assert_eq!(
            removed_offline,
            vec![
                "ALL_PROXY".to_owned(),
                "HTTPS_PROXY".to_owned(),
                "HTTP_PROXY".to_owned(),
                "SOCKS_PROXY".to_owned(),
            ]
        );

        // 显式单次命令注入仍可显式覆写
        let mut explicit = BTreeMap::new();
        explicit.insert("HTTP_PROXY".to_owned(), "http://127.0.0.1:8080".to_owned());
        assert!(!should_scrub_env_var_for_network(
            "HTTP_PROXY",
            &policy,
            &explicit,
            false
        ));
    }

    #[test]
    fn denied_read_paths_cover_credentials_and_skip_workspace_overlap() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let denied = default_denied_read_paths_for_home(&home, &ws);
        let canon_home = std::fs::canonicalize(&home).unwrap();
        for expected in [
            ".ssh",
            ".aws",
            ".medal/auth.json",
            ".medal/sessions",
            ".medal/logs",
            "Library/Keychains",
            ".config/gcloud",
            ".azure",
            ".git-credentials",
            ".pgpass",
            ".zsh_history",
            ".bash_history",
            ".claude",
            ".codex",
            ".cargo/credentials.toml",
        ] {
            assert!(
                denied.contains(&canon_home.join(expected)),
                "missing denied read path: {expected}"
            );
        }

        // 若工作区恰好就是 HOME（常见隔离测试场景），不得阻断工作区内部路径
        let overlap = default_denied_read_paths_for_home(&home, &home);
        assert_eq!(overlap, [] as [PathBuf; 0]);
    }

    #[test]
    fn protected_git_subpaths_toggles_between_whole_git_and_hooks_config_only() {
        assert_eq!(protected_git_subpaths(false), vec![PathBuf::from(".git")]);
        assert_eq!(
            protected_git_subpaths(true),
            vec![
                PathBuf::from(".git/hooks"),
                PathBuf::from(".git/config"),
                PathBuf::from(".git/config.worktree"),
                PathBuf::from(".git/info"),
            ]
        );
    }

    #[test]
    fn env_scrubbing_and_denied_reads_cover_expanded_credentials_and_auth_backups() {
        let removed = collect_scrubbed_env_keys_from_iter(
            [
                "GOOGLE_APPLICATION_CREDENTIALS",
                "PGPASSWORD",
                "MYSQL_PWD",
                "NPM_CONFIG__AUTHTOKEN",
                "REDIS_URL",
                "POSTGRES_URL",
                "JWT_SECRET",
                "CLOUD_ACCESS_KEY",
                "SAFE_ENV",
            ],
            &SandboxEnvPolicy::default(),
            &BTreeMap::new(),
        );
        assert_eq!(
            removed,
            vec![
                "CLOUD_ACCESS_KEY".to_owned(),
                "GOOGLE_APPLICATION_CREDENTIALS".to_owned(),
                "JWT_SECRET".to_owned(),
                "MYSQL_PWD".to_owned(),
                "NPM_CONFIG__AUTHTOKEN".to_owned(),
                "PGPASSWORD".to_owned(),
                "POSTGRES_URL".to_owned(),
                "REDIS_URL".to_owned(),
            ]
        );

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".medal")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(home.join(".medal/auth.json.bak.1"), "old-secret").unwrap();
        std::fs::write(home.join(".medal/auth.json.bak.2026"), "older-secret").unwrap();

        let denied = default_denied_read_paths_for_home(&home, &ws);
        let canon_home = std::fs::canonicalize(&home).unwrap();
        for expected in [
            ".medal/trusted_projects.json",
            ".medal/auth.json.bak",
            ".medal/auth.json.bak.1",
            ".medal/auth.json.bak.2026",
        ] {
            assert!(
                denied.contains(&canon_home.join(expected)),
                "missing denied credential path: {expected}"
            );
        }
    }

    #[test]
    fn git_config_enables_worktree_config_detects_extension_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let git_dir = tmp.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        std::fs::write(git_dir.join("config"), "[core]\n\tbare = false\n").unwrap();
        assert!(!git_config_enables_worktree_config(&git_dir));

        std::fs::write(
            git_dir.join("config"),
            "[core]\n\tbare = false\n[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        assert!(git_config_enables_worktree_config(&git_dir));

        std::fs::write(
            git_dir.join("config"),
            "[extensions]\n\tworktreeConfig = false\n",
        )
        .unwrap();
        assert!(!git_config_enables_worktree_config(&git_dir));
    }

    #[test]
    fn resolve_git_worktree_info_parses_gitdir_and_commondir() {
        let tmp = tempfile::tempdir().unwrap();
        let main_git = tmp.path().join("main_repo/.git");
        let wt_gitdir = main_git.join("worktrees/feat");
        let wt_ws = tmp.path().join("wt_feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_ws).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_ws.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        let info = resolve_git_worktree_info(&wt_ws).unwrap();
        assert_eq!(
            info.dot_git_file,
            std::fs::canonicalize(wt_ws.join(".git")).unwrap()
        );
        assert_eq!(info.gitdir, std::fs::canonicalize(&wt_gitdir).unwrap());
        assert_eq!(
            info.commondir,
            Some(std::fs::canonicalize(&main_git).unwrap())
        );
    }

    #[test]
    fn build_scrubbed_env_removes_secrets_and_merges_explicit_env() {
        let inherited = vec![
            (OsString::from("PATH"), OsString::from("/usr/bin")),
            (
                OsString::from("ANTHROPIC_API_KEY"),
                OsString::from("sk-secret"),
            ),
            (
                OsString::from("SOCKS_PROXY"),
                OsString::from("socks5://127.0.0.1:1080"),
            ),
            (OsString::from("MY_TOKEN"), OsString::from("tok-123")),
        ];
        let mut explicit = BTreeMap::new();
        explicit.insert("EXPLICIT".to_owned(), "val".to_owned());

        let result =
            build_scrubbed_env_from_iter(inherited, &SandboxEnvPolicy::default(), &explicit, false);
        assert_eq!(
            result,
            vec![
                (OsString::from("PATH"), OsString::from("/usr/bin")),
                (OsString::from("EXPLICIT"), OsString::from("val")),
            ]
        );
    }

    #[test]
    fn env_policy_handles_lowercase_secrets_extra_scrub_and_proxy_stripping() {
        // 大小写不敏感匹配内置密钥变量
        let removed = collect_scrubbed_env_keys_from_iter(
            ["anthropic_api_key", "OpenAI_Api_Key", "PATH"],
            &SandboxEnvPolicy::default(),
            &BTreeMap::new(),
        );
        assert_eq!(
            removed,
            vec!["OpenAI_Api_Key".to_owned(), "anthropic_api_key".to_owned()]
        );

        // scrub_secrets = false 时仍尊重显式 extra_scrub
        let custom = SandboxEnvPolicy {
            scrub_secrets: false,
            pass_through: Vec::new(),
            extra_scrub: vec!["MY_PROVIDER_TOKEN".to_owned()],
        };
        let extra_only = collect_scrubbed_env_keys_from_iter(
            [
                "ANTHROPIC_API_KEY",
                "MY_PROVIDER_TOKEN",
                "my_provider_token",
            ],
            &custom,
            &BTreeMap::new(),
        );
        assert_eq!(
            extra_only,
            vec![
                "MY_PROVIDER_TOKEN".to_owned(),
                "my_provider_token".to_owned(),
            ]
        );

        // allow_network = false 时自动剥离代理环境变量，allow_network = true 时保留
        let stripped_no_net = collect_scrubbed_env_keys_from_iter_for_network(
            [
                "HTTP_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "SOCKS_PROXY",
                "NO_PROXY",
                "PATH",
            ],
            &SandboxEnvPolicy::default(),
            &BTreeMap::new(),
            false,
        );
        assert_eq!(
            stripped_no_net,
            vec![
                "ALL_PROXY".to_owned(),
                "HTTP_PROXY".to_owned(),
                "NO_PROXY".to_owned(),
                "SOCKS_PROXY".to_owned(),
                "https_proxy".to_owned(),
            ]
        );
        let kept_with_net = collect_scrubbed_env_keys_from_iter_for_network(
            ["HTTP_PROXY", "https_proxy", "SOCKS_PROXY", "PATH"],
            &SandboxEnvPolicy::default(),
            &BTreeMap::new(),
            true,
        );
        assert_eq!(kept_with_net, [] as [String; 0]);

        // normalize_extra_writable_path 拒绝 `/` 和 `~` 并解析相对路径
        let ws = tempfile::tempdir().unwrap();
        assert_eq!(
            normalize_extra_writable_path(Path::new("/"), ws.path()),
            None
        );
        assert_eq!(
            normalize_extra_writable_path(Path::new("~"), ws.path()),
            None
        );
        let rel = normalize_extra_writable_path(Path::new("build/cache"), ws.path()).unwrap();
        assert!(rel.ends_with("build/cache"));
    }
}
