//! 工作区路径边界守卫（[`WorkspacePathGuard`]），防止 `..` 穿越、符号链接越界逃逸与 TOCTOU 竞争。

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use medal_core::{PathAccess, SandboxError};

const MAX_SYMLINK_DEPTH: usize = 32;

/// 强制将所有文件访问约束在规范化 Workspace 根目录之内的路径校验器。
///
/// 可选附加只读根目录白名单（如会话工具截断落盘目录 `spill_dir`），仅放行 [`PathAccess::Read`]，
/// 任何 [`PathAccess::Write`] 仍严格收敛在工作区之内。
/// 在 Unix 平台上提供基于目录文件描述符（`openat` + `O_NOFOLLOW`）的安全读写，消除符号链接 TOCTOU 窗口。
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
    ///
    /// 对尚未在磁盘创建的路径使用祖先规范化，确保 macOS `/var` -> `/private/var` 前缀一致。
    #[must_use]
    pub fn with_read_only_roots(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        for root in roots {
            let resolved = crate::env::canonicalize_or_parent(&root);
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

    fn find_containing_root(&self, resolved: &Path, access: PathAccess) -> Option<&Path> {
        if resolved.starts_with(&self.canonical_root) {
            return Some(&self.canonical_root);
        }
        if access == PathAccess::Read {
            return self
                .extra_read_only_roots
                .iter()
                .find(|root| resolved.starts_with(root))
                .map(PathBuf::as_path);
        }
        None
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

    /// 通过目录 FD 逐级 `openat` + `O_NOFOLLOW` 安全打开允许边界内的普通文件，
    /// 消除 `validate` 与 `File::open` 之间的符号链接 TOCTOU 竞争窗口，并拒绝 FIFO/设备文件。
    pub fn open_file_read(&self, path: &Path) -> Result<(PathBuf, std::fs::File), SandboxError> {
        let canonical = self.validate(path, PathAccess::Read)?;
        #[cfg(unix)]
        {
            self.open_file_read_unix(canonical)
        }
        #[cfg(not(unix))]
        {
            let file =
                std::fs::File::open(&canonical).map_err(|err| SandboxError::ExecutionFailed {
                    message: format!(
                        "failed to open '{}' for reading: {err}",
                        canonical.display()
                    ),
                })?;
            let meta = file
                .metadata()
                .map_err(|err| SandboxError::ExecutionFailed {
                    message: format!("failed to stat '{}': {err}", canonical.display()),
                })?;
            if !meta.is_file() {
                return Err(SandboxError::ExecutionFailed {
                    message: format!("'{}' is not a regular file", canonical.display()),
                });
            }
            Ok((canonical, file))
        }
    }

    /// 通过父目录 FD 逐级 `openat` + `O_NOFOLLOW` + 同目录临时文件原子 `renameat` 写入工作区文件，
    /// 消除写入前的符号链接 TOCTOU 竞争，并拒绝覆盖非普通文件（目录/FIFO/设备）。
    pub fn write_file_atomic(&self, path: &Path, data: &[u8]) -> Result<PathBuf, SandboxError> {
        let canonical = self.validate(path, PathAccess::Write)?;
        #[cfg(unix)]
        {
            self.write_file_atomic_unix(canonical, Some(data), None)
        }
        #[cfg(not(unix))]
        {
            if let Some(parent) = canonical.parent() {
                std::fs::create_dir_all(parent).map_err(|err| SandboxError::ExecutionFailed {
                    message: format!(
                        "failed to create parent directory '{}': {err}",
                        parent.display()
                    ),
                })?;
            }
            std::fs::write(&canonical, data).map_err(|err| SandboxError::ExecutionFailed {
                message: format!("failed to write '{}': {err}", canonical.display()),
            })?;
            Ok(canonical)
        }
    }

    /// Restore a canonical workspace file only while its content still matches the recorded edit.
    /// A missing preimage means remove the file created by that edit, never its parent directories.
    pub fn restore_checked(
        &self,
        path: &Path,
        expected: &[u8],
        before: Option<&[u8]>,
    ) -> Result<(), SandboxError> {
        let canonical = self.validate(path, PathAccess::Write)?;
        if canonical != self.canonical_root.join(path) {
            return Err(SandboxError::ExecutionFailed {
                message: format!("refusing redirected path '{}'", path.display()),
            });
        }
        #[cfg(unix)]
        {
            self.write_file_atomic_unix(canonical, before, Some(expected))
                .map(|_| ())
        }
        #[cfg(not(unix))]
        {
            let _ = (expected, before);
            Err(SandboxError::ExecutionFailed {
                message: "checked restore requires Unix directory handles".into(),
            })
        }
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

#[cfg(unix)]
mod unix_fd {
    use std::ffi::OsStr;
    use std::io::Write as _;
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use medal_core::{PathAccess, SandboxError};
    use rustix::fd::OwnedFd;
    use rustix::fs::{
        AtFlags, FileType, Mode, OFlags, fchmod, fcntl_setfl, mkdirat, open, openat, renameat,
        statat, unlinkat,
    };
    use rustix::io::Errno;

    use super::WorkspacePathGuard;

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    impl WorkspacePathGuard {
        pub(super) fn open_file_read_unix(
            &self,
            canonical: PathBuf,
        ) -> Result<(PathBuf, std::fs::File), SandboxError> {
            let Some(root) = self.find_containing_root(&canonical, PathAccess::Read) else {
                return Err(SandboxError::PathOutsideWorkspace {
                    path: canonical,
                    workspace_root: self.canonical_root.clone(),
                });
            };
            let rel =
                canonical
                    .strip_prefix(root)
                    .map_err(|_| SandboxError::PathOutsideWorkspace {
                        path: canonical.clone(),
                        workspace_root: self.canonical_root.clone(),
                    })?;

            let components = collect_normal_components(rel, &canonical, &self.canonical_root)?;
            let Some((leaf, parents)) = components.split_last() else {
                return Err(SandboxError::ExecutionFailed {
                    message: format!(
                        "'{}' is a directory, not a regular file",
                        canonical.display()
                    ),
                });
            };

            let mut dir_fd = open_root_dir_fd(root, &canonical)?;
            for seg in parents {
                dir_fd = open_child_dir_nofollow(&dir_fd, seg, &canonical, &self.canonical_root)?;
            }

            // 附带 NONBLOCK 防止并发替换成 FIFO 命名管道导致 openat 永久阻塞
            let file_fd = openat(
                &dir_fd,
                *leaf,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|err| map_openat_error(err, &canonical, &self.canonical_root, "reading"))?;

            let file = std::fs::File::from(file_fd);
            let meta = file
                .metadata()
                .map_err(|err| SandboxError::ExecutionFailed {
                    message: format!("failed to stat '{}': {err}", canonical.display()),
                })?;
            if !meta.is_file() {
                return Err(SandboxError::ExecutionFailed {
                    message: format!("'{}' is not a regular file", canonical.display()),
                });
            }
            // 对普通文件清除 NONBLOCK 标志保持标准阻塞语义
            let _ = fcntl_setfl(&file, OFlags::empty());
            Ok((canonical, file))
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn write_file_atomic_unix(
            &self,
            canonical: PathBuf,
            data: Option<&[u8]>,
            expected: Option<&[u8]>,
        ) -> Result<PathBuf, SandboxError> {
            let rel = canonical.strip_prefix(&self.canonical_root).map_err(|_| {
                SandboxError::PathOutsideWorkspace {
                    path: canonical.clone(),
                    workspace_root: self.canonical_root.clone(),
                }
            })?;
            let components = collect_normal_components(rel, &canonical, &self.canonical_root)?;
            let Some((leaf, parents)) = components.split_last() else {
                return Err(SandboxError::ExecutionFailed {
                    message: format!("cannot overwrite workspace root '{}'", canonical.display()),
                });
            };

            let mut dir_fd = open_root_dir_fd(&self.canonical_root, &canonical)?;
            let dir_mode = Mode::RUSR
                | Mode::WUSR
                | Mode::XUSR
                | Mode::RGRP
                | Mode::XGRP
                | Mode::ROTH
                | Mode::XOTH;

            for seg in parents {
                match openat(
                    &dir_fd,
                    *seg,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(next) => dir_fd = next,
                    Err(Errno::NOENT) if expected.is_none() => {
                        match mkdirat(&dir_fd, *seg, dir_mode) {
                            Ok(()) | Err(Errno::EXIST) => {}
                            Err(err) => {
                                return Err(SandboxError::ExecutionFailed {
                                    message: format!(
                                        "failed to create directory for '{}': {err}",
                                        canonical.display()
                                    ),
                                });
                            }
                        }
                        dir_fd = open_child_dir_nofollow(
                            &dir_fd,
                            seg,
                            &canonical,
                            &self.canonical_root,
                        )?;
                    }
                    Err(err) => {
                        return Err(map_openat_error(
                            err,
                            &canonical,
                            &self.canonical_root,
                            "writing",
                        ));
                    }
                }
            }

            // 校验目标路径当前并非软链接、非常规文件或只读文件（无属主写权限位），并保留已有权限位
            let default_mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH;
            let existing_mode = match statat(&dir_fd, *leaf, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => {
                    let ft = FileType::from_raw_mode(st.st_mode);
                    if ft == FileType::Symlink {
                        return Err(SandboxError::PathOutsideWorkspace {
                            path: canonical,
                            workspace_root: self.canonical_root.clone(),
                        });
                    }
                    if ft != FileType::RegularFile {
                        return Err(SandboxError::ExecutionFailed {
                            message: format!(
                                "refusing to overwrite non-regular file '{}'",
                                canonical.display()
                            ),
                        });
                    }
                    if st.st_mode & 0o200 == 0 {
                        return Err(SandboxError::ExecutionFailed {
                            message: format!(
                                "refusing to overwrite read-only file '{}' (permission denied)",
                                canonical.display()
                            ),
                        });
                    }
                    Some(Mode::from_raw_mode(st.st_mode & 0o777))
                }
                Err(Errno::NOENT) => None,
                Err(err) => {
                    return Err(SandboxError::ExecutionFailed {
                        message: format!("failed to inspect '{}': {err}", canonical.display()),
                    });
                }
            };

            let verify = || {
                if let Some(expected) = expected {
                    verify_contents(&dir_fd, leaf, &canonical, expected)?;
                }
                Ok::<_, SandboxError>(())
            };
            let Some(data) = data else {
                verify()?;
                unlinkat(&dir_fd, *leaf, AtFlags::empty()).map_err(|err| {
                    map_openat_error(err, &canonical, &self.canonical_root, "removing")
                })?;
                return Ok(canonical);
            };
            let create_mode = existing_mode.unwrap_or(default_mode);
            let (tmp_name, mut tmp_file) =
                create_unique_temp_in_dir(&dir_fd, create_mode, &canonical)?;

            if let Some(mode) = existing_mode
                && let Err(err) = fchmod(&tmp_file, mode)
            {
                drop(tmp_file);
                let _ = unlinkat(&dir_fd, tmp_name.as_str(), AtFlags::empty());
                return Err(SandboxError::ExecutionFailed {
                    message: format!(
                        "failed to preserve file permissions for '{}': {err}",
                        canonical.display()
                    ),
                });
            }

            if let Err(err) = tmp_file.write_all(data) {
                drop(tmp_file);
                let _ = unlinkat(&dir_fd, tmp_name.as_str(), AtFlags::empty());
                return Err(SandboxError::ExecutionFailed {
                    message: format!(
                        "failed to write temporary file for '{}': {err}",
                        canonical.display()
                    ),
                });
            }
            drop(tmp_file);

            if let Err(err) = verify() {
                let _ = unlinkat(&dir_fd, tmp_name.as_str(), AtFlags::empty());
                return Err(err);
            }
            if let Err(err) = renameat(&dir_fd, tmp_name.as_str(), &dir_fd, *leaf) {
                let _ = unlinkat(&dir_fd, tmp_name.as_str(), AtFlags::empty());
                return Err(SandboxError::ExecutionFailed {
                    message: format!(
                        "failed to atomically replace '{}': {err}",
                        canonical.display()
                    ),
                });
            }

            Ok(canonical)
        }
    }

    fn verify_contents(
        dir: &OwnedFd,
        leaf: &OsStr,
        path: &Path,
        expected: &[u8],
    ) -> Result<(), SandboxError> {
        use std::io::Read as _;
        let conflict = || SandboxError::ExecutionFailed {
            message: format!("file changed before restore: {}", path.display()),
        };
        let fd = openat(
            dir,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| conflict())?;
        let mut file = std::fs::File::from(fd);
        let meta = file.metadata().map_err(|_| conflict())?;
        if !meta.is_file() || meta.len() != expected.len() as u64 {
            return Err(conflict());
        }
        let mut buf = [0u8; 8192];
        for chunk in expected.chunks(buf.len()) {
            file.read_exact(&mut buf[..chunk.len()])
                .map_err(|_| conflict())?;
            if &buf[..chunk.len()] != chunk {
                return Err(conflict());
            }
        }
        if file.read(&mut buf).map_err(|_| conflict())? != 0 {
            return Err(conflict());
        }
        Ok(())
    }

    fn collect_normal_components<'a>(
        rel: &'a Path,
        canonical: &Path,
        workspace_root: &Path,
    ) -> Result<Vec<&'a OsStr>, SandboxError> {
        let mut parts = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(SandboxError::PathOutsideWorkspace {
                        path: canonical.to_path_buf(),
                        workspace_root: workspace_root.to_path_buf(),
                    });
                }
            }
        }
        Ok(parts)
    }

    fn open_root_dir_fd(root: &Path, target: &Path) -> Result<OwnedFd, SandboxError> {
        open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| SandboxError::ExecutionFailed {
            message: format!(
                "failed to open root directory '{}' for '{}': {err}",
                root.display(),
                target.display()
            ),
        })
    }

    fn open_child_dir_nofollow(
        parent: &OwnedFd,
        seg: &OsStr,
        target: &Path,
        workspace_root: &Path,
    ) -> Result<OwnedFd, SandboxError> {
        openat(
            parent,
            seg,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| map_openat_error(err, target, workspace_root, "traversing"))
    }

    fn map_openat_error(
        err: Errno,
        target: &Path,
        workspace_root: &Path,
        op: &str,
    ) -> SandboxError {
        if err == Errno::LOOP {
            return SandboxError::PathOutsideWorkspace {
                path: target.to_path_buf(),
                workspace_root: workspace_root.to_path_buf(),
            };
        }
        SandboxError::ExecutionFailed {
            message: format!("failed {op} '{}': {err}", target.display()),
        }
    }

    fn create_unique_temp_in_dir(
        dir_fd: &OwnedFd,
        mode: Mode,
        target: &Path,
    ) -> Result<(String, std::fs::File), SandboxError> {
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!(".medal-atomic-{pid}-{seq}.tmp");
            match openat(
                dir_fd,
                name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode,
            ) {
                Ok(fd) => return Ok((name, std::fs::File::from(fd))),
                Err(Errno::EXIST) => {}
                Err(err) => {
                    return Err(SandboxError::ExecutionFailed {
                        message: format!(
                            "failed to create temporary file for '{}': {err}",
                            target.display()
                        ),
                    });
                }
            }
        }
        Err(SandboxError::ExecutionFailed {
            message: format!(
                "exhausted temporary filename attempts for '{}'",
                target.display()
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use tempfile::tempdir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn checked_restore_rejects_redirects_and_stale_contents_and_preserves_modes() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempdir().unwrap();
        let guard = WorkspacePathGuard::new(dir.path()).unwrap();
        let target = dir.path().join("run");
        let rel = Path::new("run");
        std::fs::write(&target, b"abcd").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o751)).unwrap();
        symlink("run", dir.path().join("alias")).unwrap();
        assert!(
            guard
                .restore_checked(Path::new("alias"), b"abcd", None)
                .is_err()
        );
        for original in [Some(&b"old"[..]), None] {
            assert!(guard.restore_checked(rel, b"abce", original).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"abcd");
        }
        guard.restore_checked(rel, b"abcd", Some(b"")).unwrap();
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o751
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"");
        guard.restore_checked(rel, b"", None).unwrap();
        assert!(!target.exists());
        assert!(guard.restore_checked(rel, b"", Some(b"old")).is_err());
    }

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

    #[test]
    fn with_read_only_roots_canonicalizes_ancestor_for_nonexistent_spill_dir() {
        let ws = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let future_spill = parent.path().join("not-created-yet");

        let guard = WorkspacePathGuard::new(ws.path())
            .unwrap()
            .with_read_only_roots([future_spill.clone()]);

        // 随后创建目录并写入文件，即使 parent 位于 /var -> /private/var 软链接下也应命中
        std::fs::create_dir_all(&future_spill).unwrap();
        let spilled_file = future_spill.join("out.txt");
        std::fs::write(&spilled_file, "hello").unwrap();

        let (resolved, mut file) = guard.open_file_read(&spilled_file).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&spilled_file).unwrap());
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "hello");
    }

    #[test]
    fn fd_open_read_and_write_atomic_roundtrip_and_reject_outside() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let guard = WorkspacePathGuard::new(ws.path()).unwrap();

        let written_path = guard
            .write_file_atomic(Path::new("nested/dir/hello.txt"), b"v1")
            .unwrap();
        assert_eq!(
            written_path,
            guard.canonical_root().join("nested/dir/hello.txt")
        );

        let (_, mut file) = guard
            .open_file_read(Path::new("nested/dir/hello.txt"))
            .unwrap();
        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "v1");

        // 覆盖写入原子生效且不残留临时文件
        guard
            .write_file_atomic(Path::new("nested/dir/hello.txt"), b"v2-updated")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("nested/dir/hello.txt")).unwrap(),
            "v2-updated"
        );
        let leftovers: Vec<_> = std::fs::read_dir(ws.path().join("nested/dir"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(leftovers.len(), 1);

        assert!(matches!(
            guard.write_file_atomic(&outside.path().join("pwn.txt"), b"nope"),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            guard.open_file_read(&outside.path().join("pwn.txt")),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn fd_open_read_rejects_fifo_and_directories_without_hanging() {
        let ws = tempdir().unwrap();
        let guard = WorkspacePathGuard::new(ws.path()).unwrap();

        // 拒绝目录
        std::fs::create_dir_all(ws.path().join("subdir")).unwrap();
        assert!(guard.open_file_read(Path::new("subdir")).is_err());

        // 拒绝 FIFO 命名管道且绝不阻塞挂起
        let fifo = ws.path().join("hang.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        assert!(guard.open_file_read(Path::new("hang.fifo")).is_err());
        assert!(
            guard
                .write_file_atomic(Path::new("hang.fifo"), b"x")
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn fd_open_read_and_write_atomic_resist_concurrent_symlink_swap_race() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let outside_secret = outside.path().join("secret.txt");
        std::fs::write(&outside_secret, "TOP_SECRET_OUTSIDE").unwrap();

        let real_dir = ws.path().join("real_dir");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(real_dir.join("target.txt"), "INSIDE_OK").unwrap();

        let race_entry = ws.path().join("swap");
        std::fs::create_dir_all(&race_entry).unwrap();
        std::fs::write(race_entry.join("target.txt"), "INSIDE_OK").unwrap();

        let guard = Arc::new(WorkspacePathGuard::new(ws.path()).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let swap_path = race_entry.clone();
        let outside_dir = outside.path().to_path_buf();
        let backup_dir = ws.path().join("swap_backup");

        // 攻击线程高频在合法目录与指向工作区外的符号链接之间切换
        let attacker = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let _ = std::fs::rename(&swap_path, &backup_dir);
                let _ = std::os::unix::fs::symlink(&outside_dir, &swap_path);
                let _ = std::fs::remove_file(&swap_path);
                let _ = std::fs::rename(&backup_dir, &swap_path);
            }
        });

        for _ in 0..200 {
            if let Ok((_, mut f)) = guard.open_file_read(Path::new("swap/target.txt")) {
                let mut text = String::new();
                let _ = f.read_to_string(&mut text);
                assert_ne!(
                    text, "TOP_SECRET_OUTSIDE",
                    "TOCTOU race leaked outside secret!"
                );
            }
            let _ = guard.write_file_atomic(Path::new("swap/write_probe.txt"), b"inside-write");
        }

        stop.store(true, Ordering::Relaxed);
        let _ = attacker.join();

        assert!(
            !outside.path().join("write_probe.txt").exists(),
            "TOCTOU race escaped write outside workspace!"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_file_atomic_rejects_read_only_files_and_preserves_mode_despite_umask() {
        use std::os::unix::fs::PermissionsExt;

        let ws = tempdir().unwrap();
        let guard = WorkspacePathGuard::new(ws.path()).unwrap();

        // 1. 只读文件（无属主写权限位 0o200）必须拒绝覆盖且保持原内容不变
        let ro_path = ws.path().join("readonly.txt");
        std::fs::write(&ro_path, "immutable").unwrap();
        std::fs::set_permissions(&ro_path, std::fs::Permissions::from_mode(0o444)).unwrap();

        let err = guard
            .write_file_atomic(Path::new("readonly.txt"), b"overwritten")
            .unwrap_err();
        assert!(matches!(err, SandboxError::ExecutionFailed { .. }));
        assert_eq!(std::fs::read_to_string(&ro_path).unwrap(), "immutable");
        // 恢复写权限便于 tempdir 清理
        std::fs::set_permissions(&ro_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // 2. 替换已有可执行/组可写文件时，fchmod 必须完整保留原权限位（不被 umask 0o022 剥离组写位）
        let exec_path = ws.path().join("script.sh");
        std::fs::write(&exec_path, "#!/bin/sh\necho old\n").unwrap();
        std::fs::set_permissions(&exec_path, std::fs::Permissions::from_mode(0o775)).unwrap();

        guard
            .write_file_atomic(Path::new("script.sh"), b"#!/bin/sh\necho new\n")
            .unwrap();
        let actual_mode = std::fs::metadata(&exec_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(actual_mode, 0o775);
    }
}
