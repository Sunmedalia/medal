//! 受保护敏感路径与工作区 `.git` 目录写保护策略（[`ProtectedPathPolicy`]）。

use std::borrow::Cow;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use medal_protocol::CapabilityKind;
use serde_json::Value;

use super::glob::{glob_match, glob_match_lower_pattern_ci};
use super::{Policy, PolicyContext, PolicyVerdict};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeGitProtection {
    Disabled,
    BlockAll,
    BlockSensitiveMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternFastPath {
    None,
    DefaultWriteAndCredentials,
}

/// 敏感文件与密钥路径保护策略：检查文件操作入参，防止篡改 `.env`、私钥、凭据目录、`.medal.toml` 与 `.git`（含 worktree `gitdir`/`commondir`），并对敏感凭据读取要求人工审批。
#[derive(Debug, Clone)]
pub struct ProtectedPathPolicy {
    patterns: Vec<String>,
    patterns_lower: OnceLock<Vec<String>>,
    ask_read_patterns: Vec<String>,
    ask_read_patterns_lower: OnceLock<Vec<String>>,
    fast_path: PatternFastPath,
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

/// 与 [`DEFAULT_CREDENTIAL_READ_PATTERNS`] 严格等价的零分配 ASCII 快速判定。
fn matches_default_credential_rel_ascii(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    let mut last = "";
    for comp in rel.split('/') {
        if comp.eq_ignore_ascii_case(".ssh")
            || comp.eq_ignore_ascii_case(".aws")
            || comp.eq_ignore_ascii_case(".kube")
            || (comp.len() >= 5 && comp.as_bytes()[..5].eq_ignore_ascii_case(b".env."))
        {
            return true;
        }
        last = comp;
    }
    if last.eq_ignore_ascii_case(".env")
        || last.eq_ignore_ascii_case("id_rsa")
        || last.eq_ignore_ascii_case("id_ed25519")
        || last.eq_ignore_ascii_case("id_ecdsa")
        || last.eq_ignore_ascii_case("id_dsa")
        || last.eq_ignore_ascii_case(".npmrc")
        || last.eq_ignore_ascii_case(".git-credentials")
        || last.eq_ignore_ascii_case(".netrc")
        || last.eq_ignore_ascii_case(".pgpass")
    {
        return true;
    }
    let last_bytes = last.as_bytes();
    last_bytes.len() >= 4
        && (last_bytes[last_bytes.len() - 4..].eq_ignore_ascii_case(b".pem")
            || last_bytes[last_bytes.len() - 4..].eq_ignore_ascii_case(b".key"))
}

/// 默认写保护规则的超集快速阴性过滤器：若 ASCII 相对路径不含任何 `.` 开头组件、
/// 不以 `.pem`/`.key` 结尾且文件名不以 `id_` 开头，则数学上不可能命中默认写保护规则集。
fn may_match_default_write_rel_ascii(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    let mut last = "";
    for comp in rel.split('/') {
        if comp.as_bytes().first() == Some(&b'.') {
            return true;
        }
        last = comp;
    }
    let bytes = last.as_bytes();
    (bytes.len() >= 3 && bytes[..3].eq_ignore_ascii_case(b"id_"))
        || (bytes.len() >= 4
            && (bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".pem")
                || bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".key")))
}

/// 零分配快速判定不含 `..` 且为纯 ASCII UTF-8 的路径是否命中默认凭据读取规则。
/// 若路径含 `..` 或非 ASCII，返回 `None` 交由规范化完整路径回退处理。
fn try_match_default_credential_path_fast(path: &Path) -> Option<bool> {
    let mut last: Option<&str> = None;
    let mut matched_dir = false;
    for comp in path.components() {
        match comp {
            Component::ParentDir => return None,
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if !s.is_ascii() {
                    return None;
                }
                if !matched_dir
                    && (s.eq_ignore_ascii_case(".ssh")
                        || s.eq_ignore_ascii_case(".aws")
                        || s.eq_ignore_ascii_case(".kube")
                        || (s.len() >= 5 && s.as_bytes()[..5].eq_ignore_ascii_case(b".env.")))
                {
                    matched_dir = true;
                }
                last = Some(s);
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    if matched_dir {
        return Some(true);
    }
    let Some(last) = last else {
        return Some(false);
    };
    if last.eq_ignore_ascii_case(".env")
        || last.eq_ignore_ascii_case("id_rsa")
        || last.eq_ignore_ascii_case("id_ed25519")
        || last.eq_ignore_ascii_case("id_ecdsa")
        || last.eq_ignore_ascii_case("id_dsa")
        || last.eq_ignore_ascii_case(".npmrc")
        || last.eq_ignore_ascii_case(".git-credentials")
        || last.eq_ignore_ascii_case(".netrc")
        || last.eq_ignore_ascii_case(".pgpass")
    {
        return Some(true);
    }
    let last_bytes = last.as_bytes();
    Some(
        last_bytes.len() >= 4
            && (last_bytes[last_bytes.len() - 4..].eq_ignore_ascii_case(b".pem")
                || last_bytes[last_bytes.len() - 4..].eq_ignore_ascii_case(b".key")),
    )
}

/// 判断给定路径是否命中默认敏感凭据读取保护规则（如 `.env`、私钥、`.ssh`、`.aws`、`.kube`、`.npmrc` 等）。
///
/// 供文件遍历/检索工具在递归扫描目录时默认跳过敏感凭据文件，与 [`ProtectedPathPolicy`]
/// 的凭据读取保护规则保持单一事实来源。
pub fn is_protected_credential_path(path: &Path) -> bool {
    if let Some(matched) = try_match_default_credential_path_fast(path) {
        return matched;
    }
    let (rel_path, file_name) = extract_rel_and_name(path);
    if rel_path.is_ascii() {
        return matches_default_credential_rel_ascii(&rel_path);
    }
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
            patterns_lower: OnceLock::new(),
            ask_read_patterns: Vec::new(),
            ask_read_patterns_lower: OnceLock::new(),
            fast_path: PatternFastPath::None,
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
            patterns_lower: OnceLock::new(),
            ask_read_patterns: default_credential_read_ask_patterns(),
            ask_read_patterns_lower: OnceLock::new(),
            fast_path: PatternFastPath::DefaultWriteAndCredentials,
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
            patterns_lower: OnceLock::new(),
            ask_read_patterns: default_credential_read_ask_patterns(),
            ask_read_patterns_lower: OnceLock::new(),
            fast_path: PatternFastPath::DefaultWriteAndCredentials,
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
                let candidates = extract_candidate_paths(ctx.input);
                if candidates.is_empty() {
                    return PolicyVerdict::Abstain;
                }
                let worktree_dirs = match self.worktree_git_protection {
                    WorktreeGitProtection::Disabled => Vec::new(),
                    WorktreeGitProtection::BlockAll
                    | WorktreeGitProtection::BlockSensitiveMetadata => {
                        resolve_worktree_git_dirs(ctx.workspace_root)
                    }
                };
                let allow_regular_git_writes =
                    self.worktree_git_protection == WorktreeGitProtection::BlockSensitiveMetadata;
                let mut canon_root_cache = CanonRootCache::Unresolved;
                for raw_path in candidates {
                    let (variants, resolved_phys) = normalize_path_variants(
                        raw_path,
                        ctx.workspace_root,
                        &mut canon_root_cache,
                    );
                    if let Some(pattern) = self.first_matching_write_pattern(&variants) {
                        let reason = format!(
                            "access to protected path '{raw_path}' (matched '{pattern}') is blocked"
                        );
                        return if self.hard_deny {
                            PolicyVerdict::HardDeny { reason }
                        } else {
                            PolicyVerdict::Deny { reason }
                        };
                    }
                    if !worktree_dirs.is_empty()
                        && let Some(label) = matches_worktree_git_dir(
                            raw_path,
                            ctx.workspace_root,
                            resolved_phys.as_deref(),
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
                    let mut canon_root_cache = CanonRootCache::Unresolved;
                    for raw_path in extract_candidate_paths(ctx.input) {
                        let (variants, _) = normalize_path_variants(
                            raw_path,
                            ctx.workspace_root,
                            &mut canon_root_cache,
                        );
                        if let Some(pattern) = self.first_matching_write_pattern(&variants) {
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
                    return PolicyVerdict::Abstain;
                }
                if self.ask_read_patterns.is_empty() {
                    return PolicyVerdict::Abstain;
                }
                let mut canon_root_cache = CanonRootCache::Unresolved;
                for raw_path in extract_candidate_paths(ctx.input) {
                    let (variants, _) = normalize_path_variants(
                        raw_path,
                        ctx.workspace_root,
                        &mut canon_root_cache,
                    );
                    if let Some(pattern) = self.first_matching_ask_read_pattern(&variants) {
                        return PolicyVerdict::Ask {
                            reason: format!(
                                "reading sensitive credential path '{raw_path}' (matched '{pattern}') requires operator approval"
                            ),
                        };
                    }
                }
                PolicyVerdict::Abstain
            }
            _ => PolicyVerdict::Abstain,
        }
    }
}

impl ProtectedPathPolicy {
    fn patterns_lower(&self) -> &[String] {
        self.patterns_lower
            .get_or_init(|| self.patterns.iter().map(|p| p.to_lowercase()).collect())
    }

    fn ask_read_patterns_lower(&self) -> &[String] {
        self.ask_read_patterns_lower.get_or_init(|| {
            self.ask_read_patterns
                .iter()
                .map(|p| p.to_lowercase())
                .collect()
        })
    }

    fn first_matching_write_pattern<'a>(
        &'a self,
        variants: &[(String, String)],
    ) -> Option<&'a str> {
        if self.fast_path == PatternFastPath::DefaultWriteAndCredentials
            && self.case_insensitive
            && variants
                .iter()
                .all(|(rel, _)| rel.is_ascii() && !may_match_default_write_rel_ascii(rel))
        {
            return None;
        }
        self.first_matching_in_list(&self.patterns, self.patterns_lower(), variants)
    }

    fn first_matching_ask_read_pattern<'a>(
        &'a self,
        variants: &[(String, String)],
    ) -> Option<&'a str> {
        if self.fast_path == PatternFastPath::DefaultWriteAndCredentials
            && self.case_insensitive
            && variants
                .iter()
                .all(|(rel, _)| rel.is_ascii() && !matches_default_credential_rel_ascii(rel))
        {
            return None;
        }
        self.first_matching_in_list(
            &self.ask_read_patterns,
            self.ask_read_patterns_lower(),
            variants,
        )
    }

    fn first_matching_in_list<'a>(
        &self,
        patterns: &'a [String],
        patterns_lower: &[String],
        variants: &[(String, String)],
    ) -> Option<&'a str> {
        if !self.case_insensitive {
            for (rel_path, file_name) in variants {
                for pattern in patterns {
                    if glob_match(pattern, rel_path)
                        || (!file_name.is_empty() && glob_match(pattern, file_name))
                    {
                        return Some(pattern.as_str());
                    }
                }
            }
            return None;
        }

        for (rel_path, file_name) in variants {
            if rel_path.is_ascii() && file_name.is_ascii() {
                for (orig, pat_lower) in patterns.iter().zip(patterns_lower.iter()) {
                    if glob_match_lower_pattern_ci(pat_lower, rel_path)
                        || (!file_name.is_empty()
                            && glob_match_lower_pattern_ci(pat_lower, file_name))
                    {
                        return Some(orig.as_str());
                    }
                }
            } else {
                let rel_lower = rel_path.to_lowercase();
                let file_lower = file_name.to_lowercase();
                for (orig, pat_lower) in patterns.iter().zip(patterns_lower.iter()) {
                    if glob_match(pat_lower, &rel_lower)
                        || (!file_lower.is_empty() && glob_match(pat_lower, &file_lower))
                    {
                        return Some(orig.as_str());
                    }
                }
            }
        }
        None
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

enum CanonRootCache {
    Unresolved,
    Resolved(PathBuf),
    Failed,
}

impl CanonRootCache {
    fn get_or_resolve(&mut self, workspace_root: &Path) -> Option<&Path> {
        if matches!(self, Self::Unresolved) {
            *self = match std::fs::canonicalize(workspace_root) {
                Ok(path) => Self::Resolved(path),
                Err(_) => Self::Failed,
            };
        }
        match self {
            Self::Resolved(path) => Some(path.as_path()),
            Self::Unresolved | Self::Failed => None,
        }
    }
}

fn normalize_path_variants(
    raw_path: &str,
    workspace_root: &Path,
    canon_root_cache: &mut CanonRootCache,
) -> (Vec<(String, String)>, Option<PathBuf>) {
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
    let resolved_phys = canonicalize_existing_or_ancestor(&candidate);
    if let Some(ref resolved) = resolved_phys {
        // 优先直接对 workspace_root 剥离前缀：工作区根目录在启动时已规范化，命中时省去一次 canonicalize(workspace_root) 系统调用。
        let phys_stripped = if let Ok(stripped) = resolved.strip_prefix(workspace_root) {
            stripped
        } else {
            canon_root_cache
                .get_or_resolve(workspace_root)
                .and_then(|root| resolved.strip_prefix(root).ok())
                .unwrap_or(resolved.as_path())
        };
        if phys_stripped != lexical_stripped {
            let phys_pair = extract_rel_and_name(phys_stripped);
            if !variants.contains(&phys_pair) {
                variants.push(phys_pair);
            }
        }
    }

    (variants, resolved_phys)
}

fn extract_rel_and_name(path: &Path) -> (String, String) {
    let mut parts: Vec<Cow<'_, str>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                let _ = parts.pop();
            }
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy());
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    if parts.is_empty() {
        return (String::new(), String::new());
    }
    let total_len: usize = parts.iter().map(|p| p.len()).sum::<usize>() + parts.len() - 1;
    let mut rel = String::with_capacity(total_len);
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            rel.push('/');
        }
        rel.push_str(part);
    }
    let file_name = parts
        .last()
        .map_or_else(String::new, |p| p.as_ref().to_owned());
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
    resolved_phys: Option<&Path>,
    worktree_dirs: &[PathBuf],
    allow_regular_git_writes: bool,
) -> Option<&'static str> {
    let fallback;
    let resolved = if let Some(existing) = resolved_phys {
        existing
    } else {
        let path = Path::new(raw_path);
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace_root.join(path)
        };
        fallback = normalize_lexical_abs(&candidate);
        fallback.as_path()
    };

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

#[cfg(test)]
mod perf_bench {
    use std::hint::black_box;
    use std::time::Instant;

    use medal_protocol::{ConcurrencySafety, SessionId, ToolSpec};
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::PolicyEngine;

    fn median_ns(mut samples: Vec<u128>) -> u128 {
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    #[test]
    #[ignore = "micro-benchmark for perf comparison"]
    fn bench_protected_path_policy_and_snapshots() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("crates/core/src/runtime");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("turn.rs"), "fn main() {}\n").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        let read_policy = ProtectedPathPolicy::default_write_protection();
        let write_policy = ProtectedPathPolicy::default_write_protection_allowing_git();
        let sid = SessionId::new();
        let read_spec = ToolSpec {
            name: "read_file".to_owned(),
            description: String::new(),
            input_schema: Value::Null,
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        };
        let write_spec = ToolSpec {
            name: "edit_file".to_owned(),
            description: String::new(),
            input_schema: Value::Null,
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        };
        let input = json!({"path": "crates/core/src/runtime/turn.rs"});
        let read_ctx = PolicyContext {
            session_id: sid,
            workspace_root: &root,
            spec: &read_spec,
            input: &input,
            is_subagent: false,
            sandbox_enabled: true,
        };
        let write_ctx = PolicyContext {
            session_id: sid,
            workspace_root: &root,
            spec: &write_spec,
            input: &input,
            is_subagent: false,
            sandbox_enabled: true,
        };

        let mut read_samples = Vec::with_capacity(21);
        for _ in 0..21 {
            let start = Instant::now();
            for _ in 0..1_000 {
                black_box(read_policy.evaluate(black_box(&read_ctx)));
            }
            read_samples.push(start.elapsed().as_nanos());
        }

        let mut write_samples = Vec::with_capacity(21);
        for _ in 0..21 {
            let start = Instant::now();
            for _ in 0..1_000 {
                black_box(write_policy.evaluate(black_box(&write_ctx)));
            }
            write_samples.push(start.elapsed().as_nanos());
        }

        let cred_paths = [
            Path::new("crates/medal-core/src/runtime/turn.rs"),
            Path::new("crates/medal-app/src/models.rs"),
            Path::new("config/.env.production"),
            Path::new("nested/dir/keys/server.pem"),
            Path::new("docs/architecture/design.md"),
        ];
        let mut cred_samples = Vec::with_capacity(21);
        for _ in 0..21 {
            let start = Instant::now();
            let mut hits = 0usize;
            for _ in 0..10_000 {
                for p in &cred_paths {
                    hits += usize::from(is_protected_credential_path(black_box(p)));
                }
            }
            cred_samples.push(start.elapsed().as_nanos());
            black_box(hits);
        }

        let rel = Path::new("crates/core/src/runtime/turn.rs");
        let engine = PolicyEngine::safe_defaults();
        let mut snap_samples = Vec::with_capacity(21);
        for _ in 0..21 {
            let start = Instant::now();
            let mut allowed = 0usize;
            for _ in 0..1_000 {
                allowed += usize::from(crate::snapshots::snapshot_path_allowed(
                    &root,
                    black_box(rel),
                    sid,
                    Some(&engine),
                ));
            }
            snap_samples.push(start.elapsed().as_nanos());
            black_box(allowed);
        }

        println!(
            "BENCH policy_read_x1000_p50_ns={} policy_write_x1000_p50_ns={} cred_path_x50000_p50_ns={} snapshot_allowed_x1000_p50_ns={}",
            median_ns(read_samples),
            median_ns(write_samples),
            median_ns(cred_samples),
            median_ns(snap_samples),
        );
    }

    fn reference_is_protected_credential_path(path: &Path) -> bool {
        let (rel_path, file_name) = extract_rel_and_name(path);
        let rel_lower = rel_path.to_lowercase();
        let file_lower = file_name.to_lowercase();
        DEFAULT_CREDENTIAL_READ_PATTERNS.iter().any(|pattern| {
            glob_match(pattern, &rel_lower)
                || (!file_lower.is_empty() && glob_match(pattern, &file_lower))
        })
    }

    #[test]
    fn is_protected_credential_path_matches_reference_glob_loop_across_edge_cases() {
        let cases = [
            "",
            ".",
            "/",
            "src/main.rs",
            "crates/medal-core/src/runtime/turn.rs",
            ".env",
            ".ENV",
            "./.env",
            "config/.env",
            "config/.ENV",
            ".env.local",
            ".ENV.PRODUCTION",
            ".env.",
            ".env.local/sub/file.txt",
            "a/.env.foo/bar",
            "a/x.env.foo",
            "env",
            ".envrc",
            "server.pem",
            "SERVER.PEM",
            "nested/dir/tls.key",
            "nested/dir/TLS.KEY",
            ".pem",
            ".key",
            "dir.pem/file.txt",
            "dir.key/file.txt",
            "id_rsa",
            "ID_RSA",
            "keys/id_ed25519",
            "keys/id_ecdsa",
            "keys/id_dsa",
            "id_rsa.pub",
            ".ssh",
            ".SSH/config",
            "home/user/.ssh/known_hosts",
            ".ssh_backup/id_test",
            ".ssh/../safe.rs",
            "a/.ssh/../safe.rs",
            "safe/../.ssh/config",
            ".aws",
            ".AWS/credentials",
            "home/.aws/config",
            ".kube",
            ".KUBE/config",
            "home/.kube/cache/token",
            ".npmrc",
            "app/.NPMRC",
            ".npmrc/child.txt",
            ".git-credentials",
            "home/.git-credentials",
            ".netrc",
            "home/.netrc",
            ".pgpass",
            "home/.PGPASS",
            // Non-ASCII & Unicode Kelvin sign (U+212A lowercases to 'k')
            "密钥/server.\u{212A}ey",
            "中文/.env.prod",
            "中文/普通文件.rs",
            "über/.SSH/id_rsa",
            "über/safe.txt",
        ];

        for raw in cases {
            let path = Path::new(raw);
            assert_eq!(
                is_protected_credential_path(path),
                reference_is_protected_credential_path(path),
                "mismatch for path {raw:?}"
            );
        }
    }

    #[test]
    fn protected_path_policy_evaluate_preserves_matched_pattern_and_case_modes() {
        let dir = tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let sid = SessionId::new();
        let read_spec = ToolSpec {
            name: "read_file".to_owned(),
            description: String::new(),
            input_schema: Value::Null,
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        };
        let write_spec = ToolSpec {
            name: "write_file".to_owned(),
            description: String::new(),
            input_schema: Value::Null,
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        };

        let policy = ProtectedPathPolicy::default_write_protection();

        // Credential read Ask preserves exact matched pattern string
        let env_input = json!({"path": "config/.ENV.local"});
        let env_ctx = PolicyContext {
            session_id: sid,
            workspace_root: &root,
            spec: &read_spec,
            input: &env_input,
            is_subagent: false,
            sandbox_enabled: true,
        };
        assert!(matches!(
            policy.evaluate(&env_ctx),
            PolicyVerdict::Ask { ref reason } if reason.contains("matched '.env.*'")
        ));

        // Non-ASCII Kelvin sign fallback triggers *.key Ask
        let kelvin_input = json!({"path": "certs/tls.\u{212A}ey"});
        let kelvin_ctx = PolicyContext {
            session_id: sid,
            workspace_root: &root,
            spec: &read_spec,
            input: &kelvin_input,
            is_subagent: false,
            sandbox_enabled: true,
        };
        assert!(matches!(
            policy.evaluate(&kelvin_ctx),
            PolicyVerdict::Ask { ref reason } if reason.contains("matched '*.key'")
        ));

        // Normal ASCII read abstains via fast negative filter
        let safe_input = json!({"path": "crates/medal-core/src/lib.rs"});
        let safe_ctx = PolicyContext {
            session_id: sid,
            workspace_root: &root,
            spec: &read_spec,
            input: &safe_input,
            is_subagent: false,
            sandbox_enabled: true,
        };
        assert_eq!(policy.evaluate(&safe_ctx), PolicyVerdict::Abstain);

        // Case-sensitive custom policy respects uppercase mismatch
        let case_sensitive_policy =
            ProtectedPathPolicy::new(vec!["*.secret".to_owned()], false, false)
                .with_case_insensitive(false);
        let upper_input = json!({"path": "APP.SECRET"});
        let upper_ctx = PolicyContext {
            session_id: sid,
            workspace_root: &root,
            spec: &write_spec,
            input: &upper_input,
            is_subagent: false,
            sandbox_enabled: true,
        };
        assert_eq!(
            case_sensitive_policy.evaluate(&upper_ctx),
            PolicyVerdict::Abstain
        );

        let case_insensitive_policy =
            ProtectedPathPolicy::new(vec!["*.Secret".to_owned()], false, false)
                .with_case_insensitive(true);
        assert!(matches!(
            case_insensitive_policy.evaluate(&upper_ctx),
            PolicyVerdict::Deny { ref reason } if reason.contains("matched '*.Secret'")
        ));
    }
}
