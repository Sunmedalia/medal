//! 工作区路径边界守卫（[`WorkspacePathGuard`]），防止 `..` 穿越与符号链接越界逃逸。

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use medal_core::{PathAccess, SandboxError};

/// 强制将所有文件访问约束在规范化 Workspace 根目录之内的路径校验器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePathGuard {
    canonical_root: PathBuf,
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
        Ok(Self { canonical_root })
    }

    /// 返回规范化后的工作区根目录路径。
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// 校验并解析目标路径，确保其最终物理落点始终位于 [`Self::canonical_root`] 之内。
    ///
    /// - 若路径已存在：直接 `canonicalize` 并前缀校验（彻底封堵软链接指向外部目录）；
    /// - 若路径尚未创建（如新建嵌套文件）：向祖先目录回溯至最近已存在的目录并做规范化前缀校验，
    ///   同时拒绝未创建尾部出现 `..` 组件，防止越界新建文件。
    pub fn validate(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.canonical_root.join(path)
        };

        match std::fs::canonicalize(&candidate) {
            Ok(canon) => {
                if canon.starts_with(&self.canonical_root) {
                    Ok(canon)
                } else {
                    Err(SandboxError::PathOutsideWorkspace {
                        path: canon,
                        workspace_root: self.canonical_root.clone(),
                    })
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => self.validate_nonexistent(&candidate),
            Err(err) => Err(SandboxError::PathResolutionFailed {
                path: candidate,
                message: err.to_string(),
            }),
        }
    }

    fn validate_nonexistent(&self, candidate: &Path) -> Result<PathBuf, SandboxError> {
        let mut cursor = candidate.to_path_buf();
        let mut trailing_segments: Vec<OsString> = Vec::new();

        loop {
            match std::fs::canonicalize(&cursor) {
                Ok(canon_ancestor) => {
                    if !canon_ancestor.starts_with(&self.canonical_root) {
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
}
