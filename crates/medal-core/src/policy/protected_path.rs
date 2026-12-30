//! 受保护敏感路径与工作区 `.git` 目录写保护策略（[`ProtectedPathPolicy`]）。

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use medal_protocol::CapabilityKind;
use serde_json::Value;

use super::glob::glob_match;
use super::{Policy, PolicyContext, PolicyVerdict};

/// 敏感文件与密钥路径保护策略：检查文件操作入参，防止篡改 `.env`、私钥与 `.git` 目录。
#[derive(Debug, Clone)]
pub struct ProtectedPathPolicy {
    patterns: Vec<String>,
    protect_reads: bool,
    hard_deny: bool,
    case_insensitive: bool,
}

impl ProtectedPathPolicy {
    /// 自定义路径保护模式列表（默认开启大小写不敏感匹配以兼容 macOS/Windows 文件系统）。
    pub const fn new(patterns: Vec<String>, protect_reads: bool, hard_deny: bool) -> Self {
        Self {
            patterns,
            protect_reads,
            hard_deny,
            case_insensitive: true,
        }
    }

    /// 配置是否执行大小写不敏感路径匹配。
    #[must_use]
    pub const fn with_case_insensitive(mut self, case_insensitive: bool) -> Self {
        self.case_insensitive = case_insensitive;
        self
    }

    /// 生产默认写入保护：以不可绕过的 [`PolicyVerdict::HardDeny`] 保护 `.env`、证书私钥、`.cargo/config*` 与完整 `.git` 目录（含 `.git/hooks/*`）。
    pub fn default_write_protection() -> Self {
        Self {
            patterns: vec![
                ".env".to_owned(),
                ".env.*".to_owned(),
                "*.pem".to_owned(),
                "*.key".to_owned(),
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
            ],
            protect_reads: false,
            hard_deny: true,
            case_insensitive: true,
        }
    }

    /// 允许常规 `.git` 操作（如 `git commit` / `git checkout`）时的写入保护：
    /// 保留 `.env`、私钥、`.cargo/config*`、`.git` 自身以及 `.git/hooks`、`.git/config`、
    /// `.git/config.worktree`、`.git/info/attributes` 与子模块/工作树配置/钩子为不可绕过的 [`PolicyVerdict::HardDeny`]。
    pub fn default_write_protection_allowing_git() -> Self {
        Self {
            patterns: vec![
                ".env".to_owned(),
                ".env.*".to_owned(),
                "*.pem".to_owned(),
                "*.key".to_owned(),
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
                ".cargo/config".to_owned(),
                ".cargo/config.toml".to_owned(),
                "*/.cargo/config".to_owned(),
                "*/.cargo/config.toml".to_owned(),
                "id_rsa".to_owned(),
                "id_ed25519".to_owned(),
            ],
            protect_reads: false,
            hard_deny: true,
            case_insensitive: true,
        }
    }
}

impl Policy for ProtectedPathPolicy {
    fn name(&self) -> &'static str {
        "protected-paths"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        let applies = match ctx.spec.capability {
            CapabilityKind::FsWrite => true,
            CapabilityKind::FsRead => self.protect_reads,
            _ => false,
        };
        if !applies {
            return PolicyVerdict::Abstain;
        }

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

        PolicyVerdict::Abstain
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
    for key in ["path", "file_path", "target_path", "dir"] {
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
