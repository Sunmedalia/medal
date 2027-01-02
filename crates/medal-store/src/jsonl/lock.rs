//! 跨进程与进程内会话级独占写入锁（`<root_dir>/.<session_id>.lock`）。
//!
//! 同一持久化会话任意时刻只允许一个活跃写入方（如运行中的 `SessionActor` 或短暂的外部重命名/删除事务）
//! 持有独占锁；只读查看、列表扫描与导出不受阻塞。进程异常退出或崩溃后，内核自动释放 OS 文件锁。

use std::any::Any;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use medal_core::{SessionWriteGuard, SessionWriteLock, StoreError};
use medal_protocol::SessionId;

static ACTIVE_SESSION_LOCKS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) fn session_lock_file_name(session_id: &SessionId) -> String {
    format!(".{session_id}.lock")
}

/// 解析并缓存规范化的 `root_dir`（仅在 `canonicalize` 成功时写入 `OnceLock`，避免缓存未创建的非规范路径）。
pub(super) fn resolve_canonical_root(cache: &OnceLock<PathBuf>, root_dir: &Path) -> PathBuf {
    if let Some(cached) = cache.get() {
        return cached.clone();
    }
    match std::fs::canonicalize(root_dir) {
        Ok(canon) => cache.get_or_init(|| canon).clone(),
        Err(_) => root_dir.to_path_buf(),
    }
}

pub(super) fn canonical_lock_path(
    cache: &OnceLock<PathBuf>,
    root_dir: &Path,
    session_id: &SessionId,
) -> PathBuf {
    resolve_canonical_root(cache, root_dir).join(session_lock_file_name(session_id))
}

#[derive(Debug)]
pub(super) struct JsonlSessionWriteGuard {
    file: Option<File>,
    lock_path: PathBuf,
}

impl JsonlSessionWriteGuard {
    pub(super) fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for JsonlSessionWriteGuard {
    fn drop(&mut self) {
        // 先显式 flock(LOCK_UN) 再关闭文件描述符，最后移除进程内活跃集合：
        // 在多线程进程中若其他线程刚好 fork() 尚未 execve()，子进程会短暂继承同一 OFD，
        // 仅 close(fd) 会把释放推迟到子进程 execve()；显式 Unlock 可立即解除 OFD 锁。
        if let Some(file) = self.file.take() {
            #[cfg(unix)]
            let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock);
            drop(file);
        }
        let mut active = ACTIVE_SESSION_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&self.lock_path);
    }
}

impl SessionWriteGuard for JsonlSessionWriteGuard {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 供未持有长期 [`SessionWriteLock`] 的裸 `append()` 使用的短暂共享锁守卫。
///
/// 若任何进程或本进程内已有活跃写入方持有独占 [`JsonlSessionWriteGuard`]，获取共享锁将立刻返回
/// [`StoreError::SessionBusy`]；否则允许底层并发测试通过 `.jsonl` 物理文件锁正常串行追加。
pub(super) struct SharedAppendLease {
    file: Option<File>,
}

impl Drop for SharedAppendLease {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            #[cfg(unix)]
            let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock);
            drop(file);
        }
    }
}

fn open_lock_file(lock_path: &Path) -> Result<File, StoreError> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|err| StoreError::Io {
            message: format!(
                "failed to open session lock '{}': {err}",
                lock_path.display()
            ),
        })
}

fn open_lock_file_ensuring_dir(root_dir: &Path, lock_path: &Path) -> Result<File, StoreError> {
    match OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
    {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(root_dir).map_err(|dir_err| StoreError::Io {
                message: format!(
                    "failed to create session directory '{}': {dir_err}",
                    root_dir.display()
                ),
            })?;
            open_lock_file(lock_path)
        }
        Err(err) => Err(StoreError::Io {
            message: format!(
                "failed to open session lock '{}': {err}",
                lock_path.display()
            ),
        }),
    }
}

#[cfg(unix)]
fn try_flock_nonblocking(
    file: &File,
    exclusive: bool,
    session_id: SessionId,
    lock_path: &Path,
) -> Result<(), StoreError> {
    use rustix::fs::{FlockOperation, flock};
    use rustix::io::Errno;

    let op = if exclusive {
        FlockOperation::NonBlockingLockExclusive
    } else {
        FlockOperation::NonBlockingLockShared
    };
    loop {
        match flock(file, op) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(Errno::WOULDBLOCK) => {
                return Err(StoreError::SessionBusy { session_id });
            }
            Err(err) => {
                return Err(StoreError::Io {
                    message: format!("failed to lock session '{}': {err}", lock_path.display()),
                });
            }
        }
    }
}

#[cfg(not(unix))]
fn try_flock_nonblocking(
    _file: &File,
    _exclusive: bool,
    _session_id: SessionId,
    _lock_path: &Path,
) -> Result<(), StoreError> {
    Ok(())
}

pub(super) fn acquire_session_write_lock_blocking(
    canonical_root: &OnceLock<PathBuf>,
    root_dir: &Path,
    session_id: SessionId,
) -> Result<SessionWriteLock, StoreError> {
    if canonical_root.get().is_none() {
        std::fs::create_dir_all(root_dir).map_err(|err| StoreError::Io {
            message: format!(
                "failed to create session directory '{}': {err}",
                root_dir.display()
            ),
        })?;
    }

    let lock_path = canonical_lock_path(canonical_root, root_dir, &session_id);
    {
        let mut active = ACTIVE_SESSION_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !active.insert(lock_path.clone()) {
            return Err(StoreError::SessionBusy { session_id });
        }
    }

    let file = match open_lock_file_ensuring_dir(root_dir, &lock_path) {
        Ok(file) => file,
        Err(err) => {
            ACTIVE_SESSION_LOCKS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&lock_path);
            return Err(err);
        }
    };

    if let Err(err) = try_flock_nonblocking(&file, true, session_id, &lock_path) {
        drop(file);
        ACTIVE_SESSION_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&lock_path);
        return Err(err);
    }

    Ok(SessionWriteLock::new(
        session_id,
        Box::new(JsonlSessionWriteGuard {
            file: Some(file),
            lock_path,
        }),
    ))
}

pub(super) fn acquire_unleased_append_guard_blocking(
    canonical_root: &OnceLock<PathBuf>,
    root_dir: &Path,
    session_id: SessionId,
) -> Result<SharedAppendLease, StoreError> {
    if canonical_root.get().is_none() {
        std::fs::create_dir_all(root_dir).map_err(|err| StoreError::Io {
            message: format!(
                "failed to create session directory '{}': {err}",
                root_dir.display()
            ),
        })?;
    }

    let lock_path = canonical_lock_path(canonical_root, root_dir, &session_id);
    {
        let active = ACTIVE_SESSION_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.contains(&lock_path) {
            return Err(StoreError::SessionBusy { session_id });
        }
    }

    let file = open_lock_file_ensuring_dir(root_dir, &lock_path)?;
    try_flock_nonblocking(&file, false, session_id, &lock_path)?;
    Ok(SharedAppendLease { file: Some(file) })
}

/// 异步路径零系统调用校验写锁归属：
/// - `Matched`：已确认属于当前存储与会话；
/// - `Unmatched`：不匹配；
/// - `Deferred(guard_lock_path)`：当前存储尚未缓存规范根目录，延后到阻塞线程池校验。
pub(super) enum LockMatch {
    Matched,
    Unmatched,
    Deferred(PathBuf),
}

pub(super) fn match_session_write_lock(
    lock: &SessionWriteLock,
    canonical_root: &OnceLock<PathBuf>,
    session_id: SessionId,
) -> LockMatch {
    if lock.session_id() != session_id {
        return LockMatch::Unmatched;
    }
    let Some(guard) = lock.downcast_guard::<JsonlSessionWriteGuard>() else {
        return LockMatch::Unmatched;
    };
    if let Some(root) = canonical_root.get() {
        if guard.lock_path().parent() == Some(root.as_path()) {
            LockMatch::Matched
        } else {
            LockMatch::Unmatched
        }
    } else {
        LockMatch::Deferred(guard.lock_path().to_path_buf())
    }
}

pub(super) fn verify_deferred_lock_path(
    guard_lock_path: &Path,
    canonical_root: &OnceLock<PathBuf>,
    root_dir: &Path,
    session_id: SessionId,
) -> bool {
    guard_lock_path == canonical_lock_path(canonical_root, root_dir, &session_id)
}
