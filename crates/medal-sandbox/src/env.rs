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
    if !policy.scrub_secrets || explicit_env.contains_key(key) {
        return false;
    }
    if policy.pass_through.iter().any(|allowed| allowed == key) {
        return false;
    }
    if policy.extra_scrub.iter().any(|extra| extra == key) {
        return true;
    }
    if DEFAULT_SCRUBBED_ENV_VARS.contains(&key) {
        return true;
    }
    let upper = key.to_ascii_uppercase();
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
    let mut removed = BTreeSet::new();
    for key in keys {
        if should_scrub_env_var(key, policy, explicit_env) {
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
    if !policy.scrub_secrets {
        return Vec::new();
    }
    let current_keys: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .collect();
    let key_refs: Vec<&str> = current_keys.iter().map(String::as_str).collect();
    let mut removed: BTreeSet<String> =
        collect_scrubbed_env_keys_from_iter(key_refs, policy, explicit_env)
            .into_iter()
            .collect();
    // 即使当前进程未设置某静态/额外脱敏变量，也在 Command 上防御性移除。
    for &static_key in DEFAULT_SCRUBBED_ENV_VARS {
        if should_scrub_env_var(static_key, policy, explicit_env) {
            removed.insert(static_key.to_owned());
        }
    }
    for extra in &policy.extra_scrub {
        if should_scrub_env_var(extra, policy, explicit_env) {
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
    for key in collect_current_scrubbed_env_keys(policy, explicit_env) {
        cmd.env_remove(key);
    }
    cmd.envs(explicit_env);
}

/// 根据 `allow_git_write` 返回工作区内需要保持只读保护的 Git 子路径集合。
///
/// - `false`（默认）：保护整个 `.git` 目录；
/// - `true`：允许写入 `.git` 元数据以支持 `git commit`/`checkout`，但强制保留 `.git/hooks` 与 `.git/config` 只读。
pub fn protected_git_subpaths(allow_git_write: bool) -> Vec<PathBuf> {
    if allow_git_write {
        vec![PathBuf::from(".git/hooks"), PathBuf::from(".git/config")]
    } else {
        vec![PathBuf::from(".git")]
    }
}

/// 收集默认应拒绝沙箱子进程读取的宿主机敏感凭据路径，并自动排除与工作区重叠的条目。
pub fn default_denied_read_paths(workspace_root: &Path) -> Vec<PathBuf> {
    let Some(home) = current_absolute_home() else {
        return Vec::new();
    };
    default_denied_read_paths_for_home(&home, workspace_root)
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

/// 探测宿主机上真实存在的常见开发工具链缓存目录（用于按需开放写入，避免沙箱卡死 `cargo`/`go`/`npm`）。
///
/// 安全约束：绝不返回根目录 `/` 或 `$HOME` 本身，且对 Cargo 仅开放 `registry`/`git` 子目录（绝不放开 `~/.cargo` 根目录）。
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

    // XDG / macOS / npm / pip / uv 缓存
    if let Some(xdg_cache) =
        env_abs_path("XDG_CACHE_HOME").or_else(|| home.as_ref().map(|h| h.join(".cache")))
    {
        candidates.push(xdg_cache);
    }
    #[cfg(target_os = "macos")]
    if let Some(ref h) = home {
        candidates.push(h.join("Library").join("Caches"));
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
            // 绝不放开文件系统根 `/`
            continue;
        }
        if canon_home.as_deref() == Some(canon.as_path()) {
            // 绝不因错误环境变量（如 GOCACHE=$HOME）把整个家目录设为可写
            continue;
        }
        if !out.contains(&canon) {
            out.push(canon);
        }
    }
    out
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
            vec![PathBuf::from(".git/hooks"), PathBuf::from(".git/config")]
        );
    }
}
