//! 沙箱环境变量脱敏、敏感凭据路径拒读、Git Worktree 解析与开发缓存目录探测（100% 安全 Rust，零 `unsafe`）。

mod paths;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

#[cfg(any(target_os = "linux", test))]
pub(crate) use paths::git_config_enables_worktree_config;
pub(crate) use paths::{
    PROTECTED_GIT_SUBPATH_RELS, canonicalize_or_parent, expand_protected_path, is_symlink,
    resolve_git_worktree_info,
};
pub use paths::{
    default_denied_read_paths, default_denied_read_paths_for_home, default_dev_cache_paths,
    default_protected_workspace_subpaths, expand_allow_read_paths, expand_host_socket_paths,
    normalize_extra_writable_path, protected_git_subpaths, protected_workspace_control_subpaths,
};

/// 仅涵盖 LLM 提供商与 `medal` 自身密钥的环境变量子集（即便用户审批绕过 OS 沙箱也持续脱敏，防第三方脚本窃取模型密钥）。
pub const DEFAULT_LLM_API_KEY_ENV_VARS: &[&str] = &[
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
];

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

const PROXY_ENV_VARS_LOWER: &[&str] = &[
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "socks_proxy",
];

#[inline]
fn contains_ignore_ascii_case(list: &[&str], key: &str) -> bool {
    list.iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
}

#[inline]
fn ends_with_ignore_ascii_case(key: &str, suffix: &str) -> bool {
    let key_bytes = key.as_bytes();
    let suffix_bytes = suffix.as_bytes();
    key_bytes.len() >= suffix_bytes.len()
        && key_bytes[key_bytes.len() - suffix_bytes.len()..].eq_ignore_ascii_case(suffix_bytes)
}

fn should_scrub_non_explicit_env_var_for_network(
    key: &str,
    policy: &SandboxEnvPolicy,
    allow_network: bool,
) -> bool {
    if !allow_network && contains_ignore_ascii_case(PROXY_ENV_VARS, key) {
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
    if contains_ignore_ascii_case(DEFAULT_SCRUBBED_ENV_VARS, key) {
        return true;
    }
    DEFAULT_SCRUBBED_ENV_SUFFIXES
        .iter()
        .any(|suffix| ends_with_ignore_ascii_case(key, suffix))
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
    should_scrub_non_explicit_env_var_for_network(key, policy, allow_network)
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

fn append_defensive_scrubbed_env_keys(
    removed: &mut BTreeSet<String>,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) {
    // 即使当前进程未设置某静态/额外/代理变量，也在 Command 上防御性移除。
    if policy.scrub_secrets {
        for &static_key in DEFAULT_SCRUBBED_ENV_VARS {
            if !explicit_env.contains_key(static_key)
                && should_scrub_non_explicit_env_var_for_network(static_key, policy, allow_network)
            {
                removed.insert(static_key.to_owned());
            }
        }
    }
    if !allow_network {
        for &proxy_key in PROXY_ENV_VARS.iter().chain(PROXY_ENV_VARS_LOWER.iter()) {
            if !explicit_env.contains_key(proxy_key) {
                removed.insert(proxy_key.to_owned());
            }
        }
    }
    for extra in &policy.extra_scrub {
        if !explicit_env.contains_key(extra.as_str())
            && should_scrub_non_explicit_env_var_for_network(extra, policy, allow_network)
        {
            removed.insert(extra.clone());
        }
    }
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
    let mut removed = BTreeSet::new();
    for (k, _) in std::env::vars_os() {
        if let Some(key_str) = k.to_str()
            && !explicit_env.contains_key(key_str)
            && should_scrub_non_explicit_env_var_for_network(key_str, policy, allow_network)
        {
            removed.insert(key_str.to_owned());
        }
    }
    append_defensive_scrubbed_env_keys(&mut removed, policy, explicit_env, allow_network);
    removed.into_iter().collect()
}

/// 单次扫描当前进程环境，同时产出脱敏后的保留环境表与需要 `--unsetenv` 的键列表（供 Linux `bwrap` 复用）。
#[cfg(any(target_os = "linux", test))]
pub(crate) fn collect_scrubbed_env_and_unset_keys_for_network(
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> (Vec<(OsString, OsString)>, Vec<String>) {
    let mut kept = Vec::new();
    let mut removed = BTreeSet::new();
    for (k, v) in std::env::vars_os() {
        if let Some(key_str) = k.to_str() {
            if explicit_env.contains_key(key_str) {
                continue;
            }
            if should_scrub_non_explicit_env_var_for_network(key_str, policy, allow_network) {
                removed.insert(key_str.to_owned());
                continue;
            }
        }
        kept.push((k, v));
    }
    for (k, v) in explicit_env {
        kept.push((OsString::from(k), OsString::from(v)));
    }
    append_defensive_scrubbed_env_keys(&mut removed, policy, explicit_env, allow_network);
    (kept, removed.into_iter().collect())
}

/// 纯函数：基于给定的宿主环境键值集合构造脱敏后的子进程环境表（供 `Command::env_clear().envs(...)` 使用，
/// 避免把敏感环境值拼进 `bwrap --setenv` CLI 参数而泄露到 `/proc/<pid>/cmdline`）。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_scrubbed_env_from_iter(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
    allow_network: bool,
) -> Vec<(OsString, OsString)> {
    let iter = inherited.into_iter();
    let (lower, _) = iter.size_hint();
    let mut out = Vec::with_capacity(lower.saturating_add(explicit_env.len()));
    for (k, v) in iter {
        if let Some(key_str) = k.to_str() {
            if explicit_env.contains_key(key_str) {
                continue;
            }
            if should_scrub_non_explicit_env_var_for_network(key_str, policy, allow_network) {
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
#[cfg(target_os = "macos")]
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

/// 面向人工审批放行的单次脱沙箱命令（`bypass_sandbox == true`）：
/// 保留宿主机工作凭据与代理（如 `SSH_AUTH_SOCK`/`DOCKER_PASSWORD`/`GH_TOKEN`/`HTTP_PROXY`），
/// 但继续脱敏核心 LLM 提供商 API Key 及会话 `extra_scrub`（如当前活跃 `api_key_env`），防止模型密钥外泄。
pub fn apply_bypass_env_clear(
    cmd: &mut tokio::process::Command,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
) {
    let scrubbed = build_bypass_env_from_iter(std::env::vars_os(), policy, explicit_env);
    cmd.env_clear();
    cmd.envs(scrubbed);
}

fn should_scrub_non_explicit_env_var_on_bypass(key: &str, policy: &SandboxEnvPolicy) -> bool {
    if policy.pass_through.iter().any(|allowed| allowed == key) {
        return false;
    }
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
    contains_ignore_ascii_case(DEFAULT_LLM_API_KEY_ENV_VARS, key)
}

pub(crate) fn build_bypass_env_from_iter(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    policy: &SandboxEnvPolicy,
    explicit_env: &BTreeMap<String, String>,
) -> Vec<(OsString, OsString)> {
    let iter = inherited.into_iter();
    let (lower, _) = iter.size_hint();
    let mut out = Vec::with_capacity(lower.saturating_add(explicit_env.len()));
    for (k, v) in iter {
        if let Some(key_str) = k.to_str() {
            if explicit_env.contains_key(key_str) {
                continue;
            }
            if should_scrub_non_explicit_env_var_on_bypass(key_str, policy) {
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

#[cfg(test)]
mod perf_tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn single_pass_scrub_and_unset_matches_separate_passes() {
        let policy = SandboxEnvPolicy::default();
        let mut explicit = BTreeMap::new();
        explicit.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());

        for allow_network in [false, true] {
            let (kept_single, unset_single) =
                collect_scrubbed_env_and_unset_keys_for_network(&policy, &explicit, allow_network);
            let kept_separate = build_scrubbed_env_from_iter(
                std::env::vars_os(),
                &policy,
                &explicit,
                allow_network,
            );
            let unset_separate =
                collect_current_scrubbed_env_keys_for_network(&policy, &explicit, allow_network);
            assert_eq!(kept_single, kept_separate);
            assert_eq!(unset_single, unset_separate);
        }
    }

    #[test]
    #[ignore = "micro-benchmark for sandbox env scrubbing"]
    fn bench_env_scrubbing() {
        let mut inherited: Vec<(OsString, OsString)> = (0..80)
            .map(|i| {
                (
                    OsString::from(format!("APP_CONFIG_VAR_{i:03}")),
                    OsString::from(format!("value_{i:03}")),
                )
            })
            .collect();
        for key in [
            "PATH",
            "HOME",
            "USER",
            "SHELL",
            "TERM",
            "LANG",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "MY_CUSTOM_API_KEY",
            "SERVICE_SECRET",
            "DB_PASSWORD",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "SSH_AUTH_SOCK",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "TMPDIR",
            "CUSTOM_EXTRA_KEY",
            "PASS_ME_THROUGH",
        ] {
            inherited.push((OsString::from(key), OsString::from("dummy")));
        }

        let policy = SandboxEnvPolicy {
            scrub_secrets: true,
            pass_through: vec!["PASS_ME_THROUGH".to_owned()],
            extra_scrub: vec!["CUSTOM_EXTRA_KEY".to_owned()],
        };
        let mut explicit = BTreeMap::new();
        explicit.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
        explicit.insert("PAGER".to_owned(), "cat".to_owned());

        let mut scrub_samples = Vec::new();
        let mut keys_samples = Vec::new();
        for _ in 0..9 {
            let t = Instant::now();
            let mut acc = 0usize;
            for _ in 0..10_000 {
                let res = build_scrubbed_env_from_iter(
                    inherited.iter().cloned(),
                    &policy,
                    &explicit,
                    false,
                );
                acc = acc.wrapping_add(res.len());
            }
            std::hint::black_box(acc);
            scrub_samples.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let mut acc = 0usize;
            for _ in 0..5_000 {
                let keys = collect_current_scrubbed_env_keys_for_network(&policy, &explicit, false);
                acc = acc.wrapping_add(keys.len());
            }
            std::hint::black_box(acc);
            keys_samples.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        scrub_samples.sort_by(f64::total_cmp);
        keys_samples.sort_by(f64::total_cmp);
        println!(
            "BENCH_ENV build_scrubbed_10kx_ms={:.3} collect_keys_5kx_ms={:.3}",
            scrub_samples[scrub_samples.len() / 2],
            keys_samples[keys_samples.len() / 2]
        );
    }
}
