//! 工作区路径边界守卫（[`WorkspacePathGuard`]），防止 `..` 穿越与符号链接越界逃逸。

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use medal_core::{PathAccess, SandboxError};

const MAX_SYMLINK_DEPTH: usize = 32;

/// 强制将所有文件访问约束在规范化 Workspace 根目录之内的路径校验器。
///
/// 可选附加只读根目录白名单（如会话工具截断落盘目录 `spill_dir`），仅放行 [`PathAccess::Read`]，
/// 任何 [`PathAccess::Write`] 仍严格收敛在工作区之内。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePathGuard {
    canonical_root: PathBuf,
    extra_read_only_roots: Vec<PathBuf>,
}

impl WorkspacePathGuard {
    /// 规范化工作区根目录并构造边界守卫。
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self, SandboxError> {
        let root_ref = workspace_root.as_ref();
        let canonical_root =
            std::fs::canonicalize(root_ref).map_err(|err| SandboxError::PathResolutionFailed {
                path: root_ref.to_path_buf(),
                message: err.to_string(),
            })?;
        Ok(Self {
            canonical_root,
            extra_read_only_roots: Vec::new(),
        })
    }

    /// 附加仅允许 [`PathAccess::Read`] 的额外受控根目录（如截断输出落盘目录 `spill_dir`）。
    #[must_use]
    pub fn with_read_only_roots(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        for root in roots {
            let resolved = std::fs::canonicalize(&root).unwrap_or(root);
            if resolved.is_absolute() && !self.extra_read_only_roots.contains(&resolved) {
                self.extra_read_only_roots.push(resolved);
            }
        }
        self
    }

    /// 返回规范化后的工作区根目录路径。
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// 返回已注册的额外只读根目录列表。
    pub fn extra_read_only_roots(&self) -> &[PathBuf] {
        &self.extra_read_only_roots
    }

    fn is_allowed(&self, resolved: &Path, access: PathAccess) -> bool {
        if resolved.starts_with(&self.canonical_root) {
            return true;
        }
        if access == PathAccess::Read {
            return self
                .extra_read_only_roots
                .iter()
                .any(|root| resolved.starts_with(root));
        }
        false
    }

    /// 校验并解析目标路径，确保其最终物理落点始终位于允许边界之内。
    ///
    /// - 若路径已存在：直接 `canonicalize` 并按 `access` 做边界前缀校验（封堵指向外部目录的软链接）；
    /// - 若路径尚未创建（含悬空软链接场景）：逐级检查 `symlink_metadata` 追踪悬空软链接目标，
    ///   并向祖先目录回溯至最近已存在目录做规范化前缀校验，同时拒绝未创建尾部出现 `..` 组件。
    pub fn validate(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.canonical_root.join(path)
        };
        self.validate_with_depth(&candidate, access, 0)
    }

    fn validate_with_depth(
        &self,
        candidate: &Path,
        access: PathAccess,
        depth: usize,
    ) -> Result<PathBuf, SandboxError> {
        if depth > MAX_SYMLINK_DEPTH {
            return Err(SandboxError::PathResolutionFailed {
                path: candidate.to_path_buf(),
                message: "too many levels of symbolic links".to_owned(),
            });
        }

        match std::fs::canonicalize(candidate) {
            Ok(canon) => {
                if self.is_allowed(&canon, access) {
                    Ok(canon)
                } else {
                    Err(SandboxError::PathOutsideWorkspace {
                        path: canon,
                        workspace_root: self.canonical_root.clone(),
                    })
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.validate_nonexistent(candidate, access, depth)
            }
            Err(err) => Err(SandboxError::PathResolutionFailed {
                path: candidate.to_path_buf(),
                message: err.to_string(),
            }),
        }
    }

    fn validate_nonexistent(
        &self,
        candidate: &Path,
        access: PathAccess,
        depth: usize,
    ) -> Result<PathBuf, SandboxError> {
        // 去除尾随 `/` 与中间/末尾 `.` 组件，确保 `symlink_metadata` 始终作用于符号链接本身，
        // 防止 POSIX `lstat("dangling/")` 或 `lstat("dangling/.")` 强制解引用返回 NotFound 而绕过校验。
        let mut cursor: PathBuf = candidate.components().collect();
        let mut trailing_segments: Vec<OsString> = Vec::new();

        loop {
            match std::fs::canonicalize(&cursor) {
                Ok(canon_ancestor) => {
                    if !self.is_allowed(&canon_ancestor, access) {
                        return Err(SandboxError::PathOutsideWorkspace {
                            path: candidate.to_path_buf(),
                            workspace_root: self.canonical_root.clone(),
                        });
                    }
                    let mut resolved = canon_ancestor;
                    for seg in trailing_segments.into_iter().rev() {
                        resolved.push(seg);
                    }
                    return Ok(resolved);
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    // 关键防护：悬空软链接会导致 canonicalize 返回 NotFound，但 symlink_metadata 可识别它。
                    // 必须读取链接目标并递归做边界检查，封堵工作区内悬空软链接指向工作区外的写逃逸。
                    if let Ok(meta) = std::fs::symlink_metadata(&cursor)
                        && meta.file_type().is_symlink()
                    {
                        let raw_target = std::fs::read_link(&cursor).map_err(|read_err| {
                            SandboxError::PathResolutionFailed {
                                path: cursor.clone(),
                                message: read_err.to_string(),
                            }
                        })?;
                        let mut next_target = if raw_target.is_absolute() {
                            raw_target
                        } else if let Some(parent) = cursor.parent() {
                            parent.join(raw_target)
                        } else {
                            raw_target
                        };
                        for seg in trailing_segments.into_iter().rev() {
                            next_target.push(seg);
                        }
                        return self.validate_with_depth(&next_target, access, depth + 1);
                    }

                    let Some(last_comp) = cursor.components().next_back() else {
                        return Err(SandboxError::PathOutsideWorkspace {
                            path: candidate.to_path_buf(),
                            workspace_root: self.canonical_root.clone(),
                        });
                    };
                    match last_comp {
                        Component::Normal(name) => {
                            trailing_segments.push(name.to_os_string());
                        }
                        Component::CurDir => {}
                        Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                            return Err(SandboxError::PathOutsideWorkspace {
                                path: candidate.to_path_buf(),
                                workspace_root: self.canonical_root.clone(),
                            });
                        }
                    }
                    if !cursor.pop() {
                        return Err(SandboxError::PathOutsideWorkspace {
                            path: candidate.to_path_buf(),
                            workspace_root: self.canonical_root.clone(),
                        });
                    }
                }
                Err(err) => {
                    return Err(SandboxError::PathResolutionFailed {
                        path: cursor,
                        message: err.to_string(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn blocks_parent_traversal_and_allows_nested_nonexistent_writes() {
        let dir = tempdir().unwrap();
        let guard = WorkspacePathGuard::new(dir.path()).unwrap();

        let existing = dir.path().join("inside.txt");
        std::fs::write(&existing, "ok").unwrap();
        assert!(
            guard
                .validate(Path::new("inside.txt"), PathAccess::Read)
                .is_ok()
        );

        let nested_new = guard
            .validate(Path::new("sub/dir/new.txt"), PathAccess::Write)
            .unwrap();
        assert!(nested_new.starts_with(guard.canonical_root()));

        assert!(matches!(
            guard.validate(Path::new("../escape.txt"), PathAccess::Read),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(Path::new("uncreated/../../outside.txt"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn blocks_symlink_escape_outside_workspace() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();

        let link_path = ws.path().join("escape_link");
        std::os::unix::fs::symlink(outside.path(), &link_path).unwrap();

        let guard = WorkspacePathGuard::new(ws.path()).unwrap();
        assert!(matches!(
            guard.validate(Path::new("escape_link/secret.txt"), PathAccess::Read),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(Path::new("escape_link/new_outside.txt"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn blocks_dangling_symlink_write_escape_and_cycles() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();

        // 1. 指向工作区外尚不存在文件的悬空软链接必须被拦截
        let dangling_leaf = ws.path().join("evil_leaf");
        std::os::unix::fs::symlink(outside.path().join("pwned.txt"), &dangling_leaf).unwrap();

        // 2. 指向工作区外尚不存在目录的悬空软链接（带尾部子路径）必须被拦截
        let dangling_dir = ws.path().join("evil_dir");
        std::os::unix::fs::symlink(outside.path().join("new_sub"), &dangling_dir).unwrap();

        // 3. 指向工作区内合法尚不存在文件的悬空软链接允许
        let safe_dangling = ws.path().join("safe_link");
        std::os::unix::fs::symlink("nested/ok.txt", &safe_dangling).unwrap();

        // 4. 自环软链接必须安全报错而非死循环
        let loop_a = ws.path().join("loop_a");
        let loop_b = ws.path().join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();

        let guard = WorkspacePathGuard::new(ws.path()).unwrap();
        assert!(matches!(
            guard.validate(Path::new("evil_leaf"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(Path::new("evil_leaf/"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(Path::new("evil_leaf/."), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(Path::new("evil_dir/deep/file.txt"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(Path::new("evil_dir/./file.txt"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(
            guard
                .validate(Path::new("safe_link"), PathAccess::Write)
                .is_ok()
        );
        assert!(matches!(
            guard.validate(Path::new("loop_a"), PathAccess::Read),
            Err(SandboxError::PathResolutionFailed { .. })
        ));
    }

    #[test]
    fn extra_read_only_roots_allow_reads_only_and_reject_writes() {
        let ws = tempdir().unwrap();
        let spill = tempdir().unwrap();
        let spilled_file = spill.path().join("call_1.txt");
        std::fs::write(&spilled_file, "spilled output").unwrap();

        let guard = WorkspacePathGuard::new(ws.path())
            .unwrap()
            .with_read_only_roots([spill.path().to_path_buf()]);

        assert!(guard.validate(&spilled_file, PathAccess::Read).is_ok());
        assert!(matches!(
            guard.validate(&spilled_file, PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.validate(&spill.path().join("new.txt"), PathAccess::Write),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
    }
}
