//! Persistent local shell. Blocking reads, writes, startup, resize, and child reaping run off
//! the GPUI thread.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

/// Bounded capacity for pending writes into the PTY stdin writer thread.
pub(crate) const PTY_INPUT_CHANNEL_CAPACITY: usize = 256;

/// Bounded capacity for raw 16 KiB PTY stdout chunks forwarded to the VT parser thread.
pub(crate) const PTY_OUTPUT_CHANNEL_CAPACITY: usize = 64;

/// Default initial PTY row count used before the terminal canvas measures real bounds.
pub(crate) const DEFAULT_PTY_ROWS: u16 = 24;

/// Result returned when starting or spawning a local PTY shell.
pub(crate) type ShellStartResult = Result<(Shell, async_channel::Receiver<Vec<u8>>), String>;

/// Default initial PTY column count used before the terminal canvas measures real bounds.
pub(crate) const DEFAULT_PTY_COLS: u16 = 80;

fn preferred_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| {
            let path = Path::new(s);
            path.is_absolute() && path.is_file()
        })
        .unwrap_or_else(|| "/bin/sh".to_owned())
}

fn supports_login_flag(shell_path: &str) -> bool {
    matches!(
        Path::new(shell_path).file_name().and_then(|n| n.to_str()),
        Some("zsh" | "bash" | "fish")
    )
}

/// Verify that `pid` is safe to signal as a Unix process group (`-pid`).
///
/// Rejects PID 0 (caller's own process group), PID 1 (`init`/`launchd`), the current
/// process ID, and values exceeding `i32::MAX` (which could wrap when negated for `kill`).
pub(crate) fn is_safe_process_group_pid(pid: u32) -> bool {
    pid > 1 && pid != std::process::id() && i32::try_from(pid).is_ok()
}

/// Build safe `/bin/kill` arguments targeting Unix process group `-pid`.
pub(crate) fn process_group_kill_args(signal: &str, pid: u32) -> Option<[String; 4]> {
    if !is_safe_process_group_pid(pid) || signal.is_empty() {
        return None;
    }
    Some([
        "-s".to_owned(),
        signal.to_owned(),
        "--".to_owned(),
        format!("-{pid}"),
    ])
}

#[cfg(unix)]
fn signal_process_group(signal: &str, pid: u32) {
    let Some(args) = process_group_kill_args(signal, pid) else {
        return;
    };
    let _ = std::process::Command::new("/bin/kill")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Cloneable, closable, bounded handle for writing bytes to the PTY writer OS thread.
///
/// Wrapping `Option<SyncSender>` in a shared mutex ensures [`PtyWriter::close`] drops the sole
/// sender immediately—even while `alacritty_terminal::Term` still holds a cloned handle—so the
/// writer thread exits promptly and releases its master PTY file descriptor.
#[derive(Clone)]
pub(crate) struct PtyWriter {
    tx: Arc<Mutex<Option<mpsc::SyncSender<Vec<u8>>>>>,
}

impl PtyWriter {
    pub(crate) fn new(tx: mpsc::SyncSender<Vec<u8>>) -> Self {
        Self {
            tx: Arc::new(Mutex::new(Some(tx))),
        }
    }

    /// Queue `data` for the PTY without blocking the caller. Returns `false` if closed or full.
    pub(crate) fn send(&self, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return true;
        }
        let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        match tx.try_send(data) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                tracing::warn!(
                    "PTY stdin queue full ({PTY_INPUT_CHANNEL_CAPACITY}); dropping write"
                );
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    /// Drop the underlying channel sender so the PTY writer thread exits immediately.
    pub(crate) fn close(&self) {
        let mut guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = guard.take();
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }
}

/// Cloneable handle for issuing `TIOCSWINSZ` resizes off the GPUI UI thread.
#[derive(Clone)]
pub(crate) struct PtyResizer {
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
}

impl PtyResizer {
    fn new(master: Box<dyn MasterPty + Send>) -> Self {
        Self {
            master: Arc::new(Mutex::new(Some(master))),
        }
    }

    /// Apply a PTY window size change. Intended to run on a background thread.
    pub(crate) fn resize(&self, rows: u16, cols: u16) {
        let guard = self.master.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(master) = guard.as_ref() else {
            return;
        };
        if let Err(err) = master.resize(PtySize {
            rows: rows.max(1),
            cols: cols.max(2),
            ..PtySize::default()
        }) {
            tracing::warn!("PTY resize failed: {err}");
        }
    }

    fn close(&self) {
        let mut guard = self.master.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = guard.take();
    }
}

pub(crate) struct Shell {
    resizer: PtyResizer,
    child: Option<Box<dyn Child + Send + Sync>>,
    stop_flag: Arc<AtomicBool>,
    reader_alive: Arc<AtomicBool>,
    pub(crate) input: PtyWriter,
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.reap();
    }
}

impl Shell {
    pub(crate) fn resizer(&self) -> PtyResizer {
        self.resizer.clone()
    }

    pub(crate) fn reap(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        // Close bounded stdin channel first so the writer OS thread exits and drops its master FD.
        self.input.close();
        // Drop the master PTY handle so the OS can send SIGHUP to the controlling process group.
        self.resizer.close();
        if let Some(mut child) = self.child.take() {
            let pid = child.process_id();
            let reader_alive = Arc::clone(&self.reader_alive);
            let _ = std::thread::Builder::new()
                .name("medal-pty-reap".to_owned())
                .spawn(move || {
                    let already_exited = matches!(child.try_wait(), Ok(Some(_)));
                    if already_exited && !reader_alive.load(Ordering::Acquire) {
                        return;
                    }

                    #[cfg(unix)]
                    if let Some(pgid) = pid {
                        signal_process_group("HUP", pgid);
                        signal_process_group("TERM", pgid);
                    }
                    if !already_exited {
                        let _ = child.kill();
                    }

                    let mut exited = already_exited || matches!(child.try_wait(), Ok(Some(_)));
                    for _ in 0..8 {
                        if exited && !reader_alive.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        if !exited && matches!(child.try_wait(), Ok(Some(_))) {
                            exited = true;
                        }
                    }

                    #[cfg(unix)]
                    if let Some(pgid) = pid
                        && (!exited || reader_alive.load(Ordering::Acquire))
                    {
                        signal_process_group("KILL", pgid);
                    }
                    if !exited {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                });
        }
    }

    /// Spawn a local interactive login shell in `root` with an explicit initial PTY size.
    pub(crate) fn start_with_size(root: &Path, rows: u16, cols: u16) -> ShellStartResult {
        let shell_path = preferred_user_shell();
        let mut command = CommandBuilder::new(&shell_path);
        // Finder-launched macOS `.app` bundles inherit a minimal PATH without Homebrew/Cargo.
        if cfg!(target_os = "macos") && supports_login_flag(&shell_path) {
            command.arg("-l");
        }
        command.arg("-i");
        command.cwd(root);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        Self::spawn_with_size(command, rows, cols)
    }

    /// Start a local shell on a background OS thread so callers never block the GPUI UI thread.
    ///
    /// If the returned receiver is dropped before startup finishes, the newly spawned shell is
    /// reaped immediately to prevent orphaned child processes.
    pub(crate) fn start_async(
        root: PathBuf,
        rows: u16,
        cols: u16,
    ) -> async_channel::Receiver<ShellStartResult> {
        let (tx, rx) = async_channel::bounded(1);
        let tx_worker = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("medal-pty-start".to_owned())
            .spawn(move || {
                let result = Self::start_with_size(&root, rows, cols);
                if let Err(async_channel::SendError(Ok((mut shell, _)))) =
                    tx_worker.send_blocking(result)
                {
                    shell.reap();
                }
            });
        if let Err(err) = spawned {
            let _ = tx.try_send(Err(format!("failed to spawn PTY starter thread: {err}")));
        }
        rx
    }

    #[cfg(test)]
    pub(crate) fn spawn(command: CommandBuilder) -> ShellStartResult {
        Self::spawn_with_size(command, DEFAULT_PTY_ROWS, DEFAULT_PTY_COLS)
    }

    pub(crate) fn spawn_with_size(
        command: CommandBuilder,
        rows: u16,
        cols: u16,
    ) -> ShellStartResult {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(2),
                ..PtySize::default()
            })
            .map_err(|e| e.to_string())?;
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| e.to_string())?;
        drop(pair.slave);

        let (input_tx, rx) = mpsc::sync_channel::<Vec<u8>>(PTY_INPUT_CHANNEL_CAPACITY);
        let (tx, output) = async_channel::bounded(PTY_OUTPUT_CHANNEL_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let reader_alive = Arc::new(AtomicBool::new(true));
        let writer_stop = Arc::clone(&stop_flag);
        let reader_stop = Arc::clone(&stop_flag);
        let reader_alive_flag = Arc::clone(&reader_alive);

        let writer_thread = std::thread::Builder::new()
            .name("medal-pty-write".to_owned())
            .spawn(move || {
                for data in rx {
                    if writer_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if writer
                        .write_all(&data)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            });
        if let Err(err) = writer_thread {
            let mut shell = Self {
                resizer: PtyResizer::new(pair.master),
                child: Some(child),
                stop_flag,
                reader_alive,
                input: PtyWriter::new(input_tx),
            };
            shell.reap();
            return Err(format!("failed to spawn PTY writer thread: {err}"));
        }

        let reader_thread = std::thread::Builder::new()
            .name("medal-pty-read".to_owned())
            .spawn(move || {
                let _alive = AliveGuard(reader_alive_flag);
                let mut buf = [0u8; 16_384];
                loop {
                    if reader_stop.load(Ordering::Acquire) || tx.is_closed() {
                        break;
                    }
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if reader_stop.load(Ordering::Acquire)
                                || tx.send_blocking(buf[..n].to_vec()).is_err()
                            {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            });
        if let Err(err) = reader_thread {
            let mut shell = Self {
                resizer: PtyResizer::new(pair.master),
                child: Some(child),
                stop_flag,
                reader_alive,
                input: PtyWriter::new(input_tx),
            };
            shell.reap();
            return Err(format!("failed to spawn PTY reader thread: {err}"));
        }

        Ok((
            Self {
                resizer: PtyResizer::new(pair.master),
                child: Some(child),
                stop_flag,
                reader_alive,
                input: PtyWriter::new(input_tx),
            },
            output,
        ))
    }

    #[cfg(test)]
    pub(crate) fn resize(&self, rows: u16, cols: u16) {
        self.resizer.resize(rows, cols);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_group_pid_guard_rejects_unsafe_pids_and_builds_posix_args() {
        assert!(!is_safe_process_group_pid(0));
        assert!(!is_safe_process_group_pid(1));
        assert!(!is_safe_process_group_pid(std::process::id()));
        assert!(!is_safe_process_group_pid(u32::MAX));
        assert!(process_group_kill_args("TERM", 0).is_none());
        assert!(process_group_kill_args("KILL", 1).is_none());
        assert!(process_group_kill_args("", 42_000).is_none());

        let safe_pid = if std::process::id() == 42_000 {
            42_001
        } else {
            42_000
        };
        assert!(is_safe_process_group_pid(safe_pid));
        assert_eq!(
            process_group_kill_args("TERM", safe_pid),
            Some([
                "-s".to_owned(),
                "TERM".to_owned(),
                "--".to_owned(),
                format!("-{safe_pid}"),
            ])
        );
    }

    #[test]
    fn pty_writer_is_bounded_and_closes_across_clones() {
        let (tx, _rx) = mpsc::sync_channel::<Vec<u8>>(2);
        let writer = PtyWriter::new(tx);
        let clone = writer.clone();

        assert!(writer.send(b"one".to_vec()));
        assert!(clone.send(b"two".to_vec()));
        // Third write must not block and should report full.
        assert!(!writer.send(b"three".to_vec()));

        writer.close();
        assert!(clone.is_closed());
        assert!(!clone.send(b"after-close".to_vec()));
    }

    #[tokio::test]
    async fn interactive_shell_preserves_directory_and_reads_stdin() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-i");
        let (shell, output) = Shell::spawn(cmd).unwrap();
        shell.resize(31, 91);
        assert!(
            shell
                .input
                .send(
                    b"cd / && read answer\rmedal\rprintf 'result=%s:%s:' \"$PWD\" \"$answer\"; stty size; exit\r"
                        .to_vec()
                )
        );
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut bytes = Vec::new();
            while let Ok(chunk) = output.recv().await {
                bytes.extend(chunk);
            }
            bytes
        })
        .await
        .unwrap();
        let out = String::from_utf8_lossy(&bytes);
        assert!(out.contains("result=/:medal:31 91"), "{out}");
    }

    #[tokio::test]
    async fn reap_terminates_grandchild_holding_slave_pty_so_reader_exits() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "sleep 30 & echo ready; sleep 30"]);
        let (mut shell, output) = Shell::spawn(cmd).unwrap();
        let reader_alive = Arc::clone(&shell.reader_alive);

        // Wait until shell prints "ready" so the background grandchild is running.
        let mut saw_ready = false;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut acc = Vec::new();
            while let Ok(chunk) = output.recv().await {
                acc.extend(chunk);
                if String::from_utf8_lossy(&acc).contains("ready") {
                    saw_ready = true;
                    break;
                }
            }
        })
        .await;
        assert!(saw_ready, "shell should print ready");

        shell.reap();
        assert!(shell.input.is_closed());

        // Reader thread must exit promptly once process group is killed.
        let reader_exited = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while reader_alive.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok();
        assert!(reader_exited, "PTY reader thread must exit after reap");
    }
}
