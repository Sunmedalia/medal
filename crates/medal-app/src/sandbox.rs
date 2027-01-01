use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 会话级 OS 沙箱策略热更新意图（供 CLI `/sandbox` 与原生客户端共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxPolicyUpdate {
    /// 开关当前会话的 `.git` 写权限（仍硬保护 `.git/hooks` 与 `.git/config`）。
    SetGitWrite(bool),
    /// 为当前会话追加一条额外可写宿主机目录。
    AllowWrite(PathBuf),
    /// 为当前会话从敏感凭据拒读清单中豁免一条只读路径。
    AllowRead(PathBuf),
    /// 为当前会话显式放行一条宿主机 Unix Domain Socket（如 `/var/run/docker.sock`）。
    AllowSocket(PathBuf),
    /// 将当前会话的沙箱策略覆盖重置回磁盘配置基线。
    Reset,
}

/// TOML `[sandbox_policy]` 配置节（控制 Git 写入、Loopback、开发缓存与环境变量脱敏）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct SandboxPolicyConfig {
    /// 是否允许写入 `.git` 目录（默认 `false`；即使为 `true` 仍硬保护 `.git/hooks` 与 `.git/config`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_git_write: Option<bool>,
    /// 阻断外网时是否放行本地回环 `127.0.0.1` / `::1`（macOS Seatbelt 生效，默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_loopback: Option<bool>,
    /// 是否自动开放宿主机已存在的构建缓存目录可写（Cargo/Go/npm/XDG，默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_dev_caches: Option<bool>,
    /// 是否自动清洗子进程继承的常见敏感密钥环境变量（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrub_secrets: Option<bool>,
    /// 除工作区与系统临时目录外额外允许写入的宿主机目录。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_writable_paths: Vec<PathBuf>,
    /// 从默认敏感拒读清单中显式豁免允许只读访问的宿主机路径（如 `~/.kube`、`~/.docker/config.json`）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_read_paths: Vec<PathBuf>,
    /// 显式允许出站连接的宿主机 Unix Domain Socket 路径（如 `/var/run/docker.sock`、`/tmp/.s.PGSQL.5432`；在只读模式下被忽略）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_unix_sockets: Vec<PathBuf>,
    /// 显式保留透传给沙箱子进程的环境变量名白名单。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    /// 额外要求在沙箱子进程中脱敏移除的环境变量名。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_scrub_env: Vec<String>,
    /// 受控网络白名单域名（例如 `["crates.io", "registry.npmjs.org", "pypi.org"]`），通过本地 CONNECT 代理过滤且阻断内网/元数据 IP。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
}

/// 合并四级来源并受 `--sandbox read-only` 约束后的生效沙箱加固偏好。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SandboxPreferences {
    /// 是否允许写入 `.git`（仍强制保护 `.git/hooks` 与 `.git/config`）。
    pub allow_git_write: bool,
    /// 阻断外网时是否允许访问本机回环（macOS Seatbelt 生效）。
    pub allow_loopback: bool,
    /// 是否将宿主机已存在的常见构建缓存目录加入可写白名单。
    pub include_dev_caches: bool,
    /// 是否自动脱敏常见敏感密钥环境变量。
    pub scrub_secrets: bool,
    /// 额外开放可写的宿主机目录。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 从默认敏感拒读清单中显式豁免允许只读访问的宿主机路径。
    pub allow_read_paths: Vec<PathBuf>,
    /// 显式允许连接的宿主机 Unix Domain Socket 路径（只读模式下始终为空）。
    pub allow_unix_sockets: Vec<PathBuf>,
    /// 允许透传给子进程的环境变量白名单。
    pub pass_env: Vec<String>,
    /// 额外要求脱敏移除的环境变量名。
    pub extra_scrub_env: Vec<String>,
    /// 受控网络域名白名单（配合本地过滤代理使用）。
    pub allowed_domains: Vec<String>,
}

impl Default for SandboxPreferences {
    fn default() -> Self {
        Self {
            allow_git_write: false,
            allow_loopback: true,
            include_dev_caches: true,
            scrub_secrets: true,
            extra_writable_paths: Vec::new(),
            allow_read_paths: Vec::new(),
            allow_unix_sockets: Vec::new(),
            pass_env: Vec::new(),
            extra_scrub_env: Vec::new(),
            allowed_domains: Vec::new(),
        }
    }
}

impl SandboxPreferences {
    /// 按 `CLI read-only > 已信任项目 .medal.toml > 全局 config.toml > 默认值` 合并 `[sandbox_policy]`。
    pub fn merge(
        read_only: bool,
        proj: Option<&SandboxPolicyConfig>,
        glob: Option<&SandboxPolicyConfig>,
    ) -> Self {
        let def = Self::default();
        let mut extra_writable_paths = Vec::new();
        if !read_only {
            for p in glob
                .into_iter()
                .flat_map(|g| g.extra_writable_paths.iter())
                .chain(proj.into_iter().flat_map(|p| p.extra_writable_paths.iter()))
            {
                if !extra_writable_paths.contains(p) {
                    extra_writable_paths.push(p.clone());
                }
            }
        }
        let mut allow_read_paths = Vec::new();
        for p in glob
            .into_iter()
            .flat_map(|g| g.allow_read_paths.iter())
            .chain(proj.into_iter().flat_map(|p| p.allow_read_paths.iter()))
        {
            if !allow_read_paths.contains(p) {
                allow_read_paths.push(p.clone());
            }
        }
        let mut allow_unix_sockets = Vec::new();
        if !read_only {
            for p in glob
                .into_iter()
                .flat_map(|g| g.allow_unix_sockets.iter())
                .chain(proj.into_iter().flat_map(|p| p.allow_unix_sockets.iter()))
            {
                if !allow_unix_sockets.contains(p) {
                    allow_unix_sockets.push(p.clone());
                }
            }
        }
        let mut pass_env = Vec::new();
        for name in glob
            .into_iter()
            .flat_map(|g| g.pass_env.iter())
            .chain(proj.into_iter().flat_map(|p| p.pass_env.iter()))
        {
            if !pass_env.contains(name) {
                pass_env.push(name.clone());
            }
        }
        let mut extra_scrub_env = Vec::new();
        for name in glob
            .into_iter()
            .flat_map(|g| g.extra_scrub_env.iter())
            .chain(proj.into_iter().flat_map(|p| p.extra_scrub_env.iter()))
        {
            if !extra_scrub_env.contains(name) {
                extra_scrub_env.push(name.clone());
            }
        }
        let mut allowed_domains = Vec::new();
        for domain in glob
            .into_iter()
            .flat_map(|g| g.allowed_domains.iter())
            .chain(proj.into_iter().flat_map(|p| p.allowed_domains.iter()))
        {
            if !allowed_domains.contains(domain) {
                allowed_domains.push(domain.clone());
            }
        }

        Self {
            allow_git_write: !read_only
                && proj
                    .and_then(|s| s.allow_git_write)
                    .or_else(|| glob.and_then(|s| s.allow_git_write))
                    .unwrap_or(def.allow_git_write),
            allow_loopback: proj
                .and_then(|s| s.allow_loopback)
                .or_else(|| glob.and_then(|s| s.allow_loopback))
                .unwrap_or(def.allow_loopback),
            include_dev_caches: !read_only
                && proj
                    .and_then(|s| s.include_dev_caches)
                    .or_else(|| glob.and_then(|s| s.include_dev_caches))
                    .unwrap_or(def.include_dev_caches),
            scrub_secrets: proj
                .and_then(|s| s.scrub_secrets)
                .or_else(|| glob.and_then(|s| s.scrub_secrets))
                .unwrap_or(def.scrub_secrets),
            extra_writable_paths,
            allow_read_paths,
            allow_unix_sockets,
            pass_env,
            extra_scrub_env,
            allowed_domains,
        }
    }

    /// 生成供系统提示词 `<workspace_context>` 消费的简洁确定性沙箱边界摘要（保持会话内字节稳定以命中 Prompt Cache）。
    pub fn prompt_boundary_summary(&self, read_only: bool) -> String {
        let net_desc = if self.allowed_domains.is_empty() {
            "off by default"
        } else {
            "allowlist proxy by default"
        };
        let git_desc = if self.allow_git_write && !read_only {
            "allowed (hooks/config locked)"
        } else {
            "read-only"
        };
        let sock_desc = if !self.allow_unix_sockets.is_empty() && !read_only {
            "explicitly configured only"
        } else {
            "blocked"
        };
        if read_only {
            format!(
                "read-only workspace; network={net_desc}, git_write=read-only, host_sockets=blocked, bypass_sandbox=disabled"
            )
        } else {
            format!(
                "network={net_desc}, git_write={git_desc}, host_sockets={sock_desc}; use allow_network=true for internet or bypass_sandbox=true with justification for host daemons/credentials"
            )
        }
    }
}
