//! 受保护敏感路径与工作区 `.git` 目录写保护策略（[`ProtectedPathPolicy`]）。

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use medal_protocol::CapabilityKind;
use serde_json::Value;

use super::glob::glob_match;
use super::{Policy, PolicyContext, PolicyVerdict};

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
                ".medal".to_owned(),
                ".medal/*".to_owned(),
                "*/.medal".to_owned(),
                "*/.medal/*".to_owned(),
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
                ".medal".to_owned(),
                ".medal/*".to_owned(),
                "*/.medal".to_owned(),
                "*/.medal/*".to_owned(),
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
