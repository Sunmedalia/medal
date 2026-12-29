//! 沙箱环境变量脱敏、敏感凭据路径拒读与开发缓存目录探测（100% 安全 Rust，零 `unsafe`）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// 默认在沙箱子进程中清洗的常见密钥/凭据环境变量名。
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
    // 云厂商、代码托管与包仓库凭据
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
];

/// 按后缀保守识别的敏感密钥变量尾缀（不误伤常规构建变量）。
const DEFAULT_SCRUBBED_ENV_SUFFIXES: &[&str] = &["_API_KEY", "_SECRET_KEY", "_SECRET_ACCESS_KEY"];

/// 当 `allow_network == false` 时需要剥离的代理环境变量（防通过本机 Loopback 代理逃逸联网）。
const PROXY_ENV_VARS: &[&str] = &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

/// 默认拒绝沙箱子进程读取的宿主机 `$HOME` 相对敏感路径（目录或单文件）。
const DEFAULT_HOME_DENIED_READ_RELPATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker/config.json",
    ".netrc",
    ".medal/auth.json",
    ".config/gh/hosts.yml",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
];

/// 控制沙箱子进程环境变量脱敏行为的策略配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxEnvPolicy {
    /// 是否默认移除常见密钥环境变量（默认 `true`）。
    pub scrub_secrets: bool,
    /// 显式保留透传给子进程的环境变量名白名单（优先级高于脱敏规则）。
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
/// 防止本机 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 结合 Loopback 放行绕过无网沙箱。
pub fn should_scrub_env_var_for_network(
    key: &str,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> bool {
    if explicit_env.contains_key(key) {
        return false;
    }
    if policy.pass_through.iter().any(|allowed| allowed == key) {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    if !allow_network && PROXY_ENV_VARS.contains(&upper.as_str()) {
        return true;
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

/// 根据 `allow_git_write` 返回工作区内需要保持只读保护的 Git 子路径集合。
///
/// - `false`（默认）：保护整个 `.git` 目录；
/// - `true`：允许写入 `.git` 元数据以支持 `git commit`/`checkout`，但强制保留
///   `.git/hooks`、`.git/config`、`.git/config.worktree` 与 `.git/info/attributes` 只读。
pub fn protected_git_subpaths(allow_git_write: bool) -> Vec<PathBuf> {
    if allow_git_write {
        vec![
            PathBuf::from(".git/hooks"),
            PathBuf::from(".git/config"),
            PathBuf::from(".git/config.worktree"),
            PathBuf::from(".git/info/attributes"),
        ]
    } else {
        vec![PathBuf::from(".git")]
    }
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
    }
    for single_var in [
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CONFIG_FILE",
        "GNUPGHOME",
        "NPM_CONFIG_USERCONFIG",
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
            ],
            &policy,
            &explicit,
        );
        assert_eq!(
            removed,
            vec![
                "ANTHROPIC_API_KEY".to_owned(),
                "CUSTOM_PROVIDER_API_KEY".to_owned(),
                "MY_GATEWAY_CRED".to_owned(),
                "STRIPE_SECRET_KEY".to_owned(),
            ]
        );

        let disabled = SandboxEnvPolicy::disabled();
        let none_removed = collect_scrubbed_env_keys_from_iter(
            ["ANTHROPIC_API_KEY", "AWS_SECRET_ACCESS_KEY"],
            &disabled,
            &BTreeMap::new(),
        );
        assert_eq!(none_removed, [] as [String; 0]);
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
        assert!(denied.contains(&canon_home.join(".ssh")));
        assert!(denied.contains(&canon_home.join(".aws")));
        assert!(denied.contains(&canon_home.join(".medal/auth.json")));
        assert!(denied.contains(&canon_home.join(".cargo/credentials.toml")));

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
                PathBuf::from(".git/info/attributes"),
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
            ["HTTP_PROXY", "https_proxy", "ALL_PROXY", "NO_PROXY", "PATH"],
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
                "https_proxy".to_owned(),
            ]
        );
        let kept_with_net = collect_scrubbed_env_keys_from_iter_for_network(
            ["HTTP_PROXY", "https_proxy", "PATH"],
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
