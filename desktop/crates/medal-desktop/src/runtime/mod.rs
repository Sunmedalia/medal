//! Background Tokio runtime, session bridge actor, persistence, and workspace indexing.

pub mod bridge;
pub mod file_manager;
pub mod git_ops;
pub mod persistence;
pub mod protocol;
pub(crate) mod pty;
pub mod session_store;

pub mod workspace_index;

use std::future::Future;
use std::io;
use std::sync::Arc;

use gpui::{App, Global};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::JoinHandle;

/// Shared multi-threaded Tokio runtime stored as a GPUI [`Global`].
///
/// GPUI runs on its own platform main thread and foreground executor, while `medal-core`,
/// `medal-provider`, `medal-store`, and `medal-bootstrap` rely on Tokio I/O and timers.
/// Owning one dedicated multi-thread runtime with `"medal-tokio"` worker threads keeps
/// both executors cleanly decoupled without nested `block_on` calls.
#[derive(Debug, Clone)]
pub struct TokioRuntime {
    runtime: Arc<Runtime>,
}

impl Global for TokioRuntime {}

impl TokioRuntime {
    /// Build a new multi-threaded Tokio runtime with all drivers enabled (`"medal-tokio"`).
    pub fn new() -> io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .thread_name("medal-tokio")
            .build()?;
        Ok(Self {
            runtime: Arc::new(runtime),
        })
    }

    /// Wrap an existing shared Tokio [`Runtime`].
    pub const fn from_runtime(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }

    /// Ensure a [`TokioRuntime`] global is registered on the GPUI [`App`] and return a clone.
    pub fn init_global(cx: &mut App) -> io::Result<Self> {
        if let Some(existing) = cx.try_global::<Self>() {
            return Ok(existing.clone());
        }
        let runtime = Self::new()?;
        cx.set_global(runtime.clone());
        Ok(runtime)
    }

    /// Return a clonable [`Handle`] to the underlying Tokio runtime.
    pub fn handle(&self) -> Handle {
        self.runtime.handle().clone()
    }

    /// Borrow the underlying shared Tokio [`Runtime`].
    pub const fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }

    /// Spawn an async future onto the background Tokio runtime.
    pub fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.runtime.spawn(fut)
    }

    /// Spawn a blocking closure onto the Tokio blocking thread pool.
    pub fn spawn_blocking<F, R>(&self, func: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.runtime.spawn_blocking(func)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokio_runtime_spawns_on_named_worker_threads() {
        let rt = TokioRuntime::new().expect("build TokioRuntime");
        let thread_name = rt.handle().block_on(async {
            rt.spawn(async { std::thread::current().name().unwrap_or_default().to_owned() })
                .await
                .expect("join spawned task")
        });
        assert_eq!(thread_name, "medal-tokio");

        let sum = rt.handle().block_on(async {
            rt.spawn_blocking(|| 20 + 22)
                .await
                .expect("join blocking task")
        });
        assert_eq!(sum, 42);
    }
}
