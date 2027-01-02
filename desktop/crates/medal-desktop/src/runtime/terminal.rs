//! Safe (`#![forbid(unsafe_code)]`) interactive workspace command runner for Medal Desktop.
//!
//! Spawns user commands inside the active workspace directory via `$SHELL -lc <cmd>` (falling back
//! to `/bin/sh -lc <cmd>`), strips ANSI escape sequences cleanly, streams stdout/stderr chunks over
//! `async_channel`, tracks exit code and elapsed duration, supports immediate cancellation, and
//! maintains a bounded 100-entry command history ring.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::runtime::TokioRuntime;

/// Maximum number of recent commands retained by [`CommandHistoryRing`].
pub const MAX_TERMINAL_HISTORY: usize = 100;

const READ_BUF_BYTES: usize = 4096;
const EVENT_CHANNEL_CAPACITY: usize = 512;

/// Single ANSI-stripped output chunk streamed from a running workspace command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalOutputChunk {
    /// `true` for standard error, `false` for standard output.
    pub is_stderr: bool,
    /// UTF-8 text chunk with ANSI escape sequences removed.
    pub text: String,
}

/// Lifecycle and streaming output events emitted by [`TerminalRunnerHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Command execution started.
    Started {
        /// Command line passed to the shell.
        command: String,
    },
    /// Incremental stdout or stderr text chunk.
    Output(TerminalOutputChunk),
    /// Command finished (normally, via signal, or after cancellation).
    Finished {
        /// Process exit code, or `None` if terminated by signal or cancelled.
        exit_code: Option<i32>,
        /// Wall-clock duration in milliseconds.
        elapsed_ms: u64,
        /// `true` if terminated via [`TerminalRunnerHandle::cancel`] / [`TerminalRunnerHandle::stop`].
        cancelled: bool,
    },
    /// Process failed to spawn or encountered a fatal I/O error before completion.
    Error(String),
}

/// Bounded FIFO ring buffer of recently executed terminal commands with Up/Down cursor navigation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandHistoryRing {
    entries: VecDeque<String>,
    cursor: Option<usize>,
}

impl CommandHistoryRing {
    /// Create a new empty command history ring.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a non-empty command, avoiding consecutive duplicates and enforcing [`MAX_TERMINAL_HISTORY`].
    pub fn push(&mut self, command: impl Into<String>) {
        let trimmed = command.into().trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.back().is_some_and(|last| last == &trimmed) {
            self.cursor = None;
            return;
        }
        while self.entries.len() >= MAX_TERMINAL_HISTORY {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back(trimmed);
        self.cursor = None;
    }

    /// Step backward (Up arrow) through command history.
    pub fn prev(&mut self) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }
        let next_idx = match self.cursor {
            None => self.entries.len() - 1,
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.cursor = Some(next_idx);
        self.entries.get(next_idx).map(String::as_str)
    }

    /// Step forward (Down arrow) through command history; returns `None` when moving past the newest entry.
    pub fn next_entry(&mut self) -> Option<&str> {
        let idx = self.cursor?;
        if idx + 1 >= self.entries.len() {
            self.cursor = None;
            None
        } else {
            let next_idx = idx + 1;
            self.cursor = Some(next_idx);
            self.entries.get(next_idx).map(String::as_str)
        }
    }

    /// Reset history navigation cursor back to the live prompt.
    pub const fn reset_cursor(&mut self) {
        self.cursor = None;
    }

    /// Borrow all stored history entries from oldest to newest.
    pub const fn entries(&self) -> &VecDeque<String> {
        &self.entries
    }

    /// Number of commands stored in history.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the history ring is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Interactive single-command workspace shell runner backed by Tokio child processes.
#[derive(Debug)]
pub struct TerminalRunnerHandle {
    runtime: Handle,
    workspace_root: PathBuf,
    event_tx: async_channel::Sender<TerminalEvent>,
    event_rx: async_channel::Receiver<TerminalEvent>,
    running: Arc<AtomicBool>,
    cancel_tx: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
    history: CommandHistoryRing,
}

impl Drop for TerminalRunnerHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl TerminalRunnerHandle {
    /// Construct a new [`TerminalRunnerHandle`] using the shared desktop [`TokioRuntime`].
    pub fn new(rt: &TokioRuntime, workspace_root: PathBuf) -> Self {
        Self::from_handle(rt.handle(), workspace_root)
    }

    /// Construct a new [`TerminalRunnerHandle`] bound directly to a Tokio [`Handle`].
    pub fn from_handle(runtime: Handle, workspace_root: PathBuf) -> Self {
        let (event_tx, event_rx) = async_channel::bounded(EVENT_CHANNEL_CAPACITY);
        Self {
            runtime,
            workspace_root,
            event_tx,
            event_rx,
            running: Arc::new(AtomicBool::new(false)),
            cancel_tx: Arc::new(StdMutex::new(None)),
            history: CommandHistoryRing::new(),
        }
    }

    /// Update the working directory used for subsequent commands.
    pub fn set_workspace_root(&mut self, workspace_root: PathBuf) {
        self.workspace_root = workspace_root;
    }

    /// Borrow the event stream receiver for GPUI or async consumers.
    pub const fn events(&self) -> &async_channel::Receiver<TerminalEvent> {
        &self.event_rx
    }

    /// Clone the multi-consumer event stream receiver.
    pub fn clone_events(&self) -> async_channel::Receiver<TerminalEvent> {
        self.event_rx.clone()
    }

    /// Return `true` while a command is currently executing.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Borrow the bounded 100-entry command history ring.
    pub const fn history(&self) -> &CommandHistoryRing {
        &self.history
    }

    /// Mutably borrow the bounded 100-entry command history ring.
    pub const fn history_mut(&mut self) -> &mut CommandHistoryRing {
        &mut self.history
    }

    /// Start executing `command` inside `workspace_root` via `$SHELL -lc <command>`.
    pub fn run_command(&mut self, command: impl Into<String>) -> Result<(), String> {
        let cmd_str = command.into();
        let trimmed = cmd_str.trim().to_owned();
        if trimmed.is_empty() {
            return Err("Command must not be empty.".to_owned());
        }
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("A terminal command is already running; stop it first.".to_owned());
        }

        self.history.push(trimmed.clone());
        let (cancel_tx, cancel_rx) = oneshot::channel();
        if let Ok(mut guard) = self.cancel_tx.lock() {
            *guard = Some(cancel_tx);
        }

        let workspace_root = self.workspace_root.clone();
        let event_tx = self.event_tx.clone();
        let running = Arc::clone(&self.running);
        let cancel_slot = Arc::clone(&self.cancel_tx);

        drop(self.runtime.spawn(async move {
            run_command_task(
                workspace_root,
                trimmed,
                cancel_rx,
                event_tx,
                running,
                cancel_slot,
            )
            .await;
        }));
        Ok(())
    }

    /// Request immediate termination of any currently running command.
    pub fn cancel(&self) {
        if let Ok(mut guard) = self.cancel_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
    }

    /// Alias for [`Self::cancel`].
    pub fn stop(&self) {
        self.cancel();
    }
}

async fn run_command_task(
    workspace_root: PathBuf,
    command: String,
    mut cancel_rx: oneshot::Receiver<()>,
    event_tx: async_channel::Sender<TerminalEvent>,
    running: Arc<AtomicBool>,
    cancel_slot: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
) {
    let started = Instant::now();
    let _ = event_tx
        .send(TerminalEvent::Started {
            command: command.clone(),
        })
        .await;

    let shell = preferred_user_shell();
    let mut proc_cmd = Command::new(&shell);
    proc_cmd
        .args(["-lc", &command])
        .current_dir(&workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match proc_cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            finish_cleanup(&running, &cancel_slot);
            let _ = event_tx
                .send(TerminalEvent::Error(format!(
                    "Failed to spawn '{shell}': {err}"
                )))
                .await;
            let _ = event_tx
                .send(TerminalEvent::Finished {
                    exit_code: None,
                    elapsed_ms: duration_to_ms(started.elapsed()),
                    cancelled: false,
                })
                .await;
            return;
        }
    };

    let stdout_task = child.stdout.take().map(|stdout| {
        let tx = event_tx.clone();
        tokio::spawn(async move {
            pump_stream(stdout, false, tx).await;
        })
    });
    let stderr_task = child.stderr.take().map(|stderr| {
        let tx = event_tx.clone();
        tokio::spawn(async move {
            pump_stream(stderr, true, tx).await;
        })
    });

    let mut cancelled = false;
    let exit_code = tokio::select! {
        biased;
        _ = &mut cancel_rx => {
            cancelled = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
            None
        }
        status = child.wait() => {
            match status {
                Ok(exit) => exit.code(),
                Err(err) => {
                    let _ = event_tx
                        .send(TerminalEvent::Error(format!("Process wait failed: {err}")))
                        .await;
                    None
                }
            }
        }
    };

    if let Some(handle) = stdout_task {
        let _ = handle.await;
    }
    if let Some(handle) = stderr_task {
        let _ = handle.await;
    }

    finish_cleanup(&running, &cancel_slot);
    let _ = event_tx
        .send(TerminalEvent::Finished {
            exit_code,
            elapsed_ms: duration_to_ms(started.elapsed()),
            cancelled,
        })
        .await;
}

fn finish_cleanup(running: &AtomicBool, cancel_slot: &StdMutex<Option<oneshot::Sender<()>>>) {
    if let Ok(mut guard) = cancel_slot.lock() {
        *guard = None;
    }
    running.store(false, Ordering::Release);
}

async fn pump_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    is_stderr: bool,
    event_tx: async_channel::Sender<TerminalEvent>,
) {
    let mut buf = [0u8; READ_BUF_BYTES];
    let mut carry: Vec<u8> = Vec::new();

    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                carry.extend_from_slice(&buf[..n]);
                let raw = take_valid_utf8_prefix(&mut carry);
                let cleaned = strip_ansi_escapes(&raw);
                if !cleaned.is_empty()
                    && event_tx
                        .send(TerminalEvent::Output(TerminalOutputChunk {
                            is_stderr,
                            text: cleaned,
                        }))
                        .await
                        .is_err()
                {
                    return;
                }
            }
        }
    }

    if !carry.is_empty() {
        let tail = String::from_utf8_lossy(&carry);
        let cleaned = strip_ansi_escapes(&tail);
        if !cleaned.is_empty() {
            let _ = event_tx
                .send(TerminalEvent::Output(TerminalOutputChunk {
                    is_stderr,
                    text: cleaned,
                }))
                .await;
        }
    }
}

fn take_valid_utf8_prefix(carry: &mut Vec<u8>) -> String {
    match std::str::from_utf8(carry) {
        Ok(valid) => {
            let out = valid.to_owned();
            carry.clear();
            out
        }
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if err.error_len().is_some() {
                // Invalid byte sequence (not an incomplete trailing char): decode lossily and flush.
                let out = String::from_utf8_lossy(carry).into_owned();
                carry.clear();
                out
            } else if valid_up_to > 0 {
                let valid = String::from_utf8_lossy(&carry[..valid_up_to]).into_owned();
                carry.drain(..valid_up_to);
                valid
            } else {
                String::new()
            }
        }
    }
}

fn preferred_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && std::path::Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/sh".to_owned())
}

fn duration_to_ms(dur: std::time::Duration) -> u64 {
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

/// Strip ANSI CSI, OSC, and single-character ESC control sequences from terminal output.
pub fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1B {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ <param bytes 0x30..=0x3F>* <intermediate 0x20..=0x2F>* <final 0x40..=0x7E>
                    i += 1;
                    while i < bytes.len() && (0x20..=0x3F).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL 0x07 | ST ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'(' | b')' | b'*' | b'+' => {
                    // Character set selection: ESC ( X
                    i = (i + 2).min(bytes.len());
                }
                _ => {
                    // Two-byte ESC sequence.
                    i += 1;
                }
            }
            continue;
        }

        if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 1;
                continue;
            }
            i += 1;
            continue;
        }

        // Copy valid UTF-8 scalar cleanly.
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn strip_ansi_escapes_handles_csi_osc_crlf_and_unicode() {
        let raw = "\x1b[32;1mPASS\x1b[0m \x1b]0;window title\x07hello 世界\r\n\x1b[?25lbar\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\n";
        assert_eq!(strip_ansi_escapes(raw), "PASS hello 世界\nbarlink\n");
    }

    #[test]
    fn command_history_ring_bounds_at_100_dedupes_consecutive_and_navigates() {
        let mut ring = CommandHistoryRing::new();
        for i in 0..120 {
            ring.push(format!("cmd-{i}"));
        }
        assert_eq!(ring.len(), MAX_TERMINAL_HISTORY);
        assert_eq!(ring.entries().front().map(String::as_str), Some("cmd-20"));
        assert_eq!(ring.entries().back().map(String::as_str), Some("cmd-119"));

        // Consecutive duplicate ignored.
        ring.push("cmd-119");
        assert_eq!(ring.len(), MAX_TERMINAL_HISTORY);

        assert_eq!(ring.prev(), Some("cmd-119"));
        assert_eq!(ring.prev(), Some("cmd-118"));
        assert_eq!(ring.next_entry(), Some("cmd-119"));
        assert_eq!(ring.next_entry(), None);
    }

    #[test]
    fn terminal_runner_streams_stdout_stderr_exit_code_and_cancels() {
        let ws = tempdir().expect("tempdir");
        let rt = TokioRuntime::new().expect("runtime");
        let mut runner = TerminalRunnerHandle::new(&rt, ws.path().to_path_buf());

        runner
            .run_command("printf '\\033[31mhello\\033[0m\\n'; printf 'oops\\n' >&2; exit 7")
            .expect("start command");

        let (stdout, stderr, exit_code, cancelled) = rt.handle().block_on(async {
            let mut out = String::new();
            let mut err = String::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let (code, was_cancelled) = loop {
                let ev = tokio::time::timeout_at(deadline, runner.events().recv())
                    .await
                    .expect("timeout")
                    .expect("channel open");
                match ev {
                    TerminalEvent::Output(chunk) => {
                        if chunk.is_stderr {
                            err.push_str(&chunk.text);
                        } else {
                            out.push_str(&chunk.text);
                        }
                    }
                    TerminalEvent::Finished {
                        exit_code,
                        cancelled,
                        ..
                    } => break (exit_code, cancelled),
                    TerminalEvent::Started { .. } => {}
                    TerminalEvent::Error(e) => panic!("unexpected terminal error: {e}"),
                }
            };
            (out, err, code, was_cancelled)
        });

        assert_eq!(stdout, "hello\n");
        assert_eq!(stderr, "oops\n");
        assert_eq!(exit_code, Some(7));
        assert!(!cancelled);
        assert!(!runner.is_running());

        // Test cancellation on a long-running command.
        runner.run_command("sleep 30").expect("start sleep");
        assert!(runner.is_running());
        // Reject concurrent command while running.
        assert!(runner.run_command("echo nope").is_err());

        rt.handle().block_on(async {
            let ev = tokio::time::timeout(Duration::from_secs(5), runner.events().recv())
                .await
                .expect("started timeout")
                .expect("channel open");
            assert!(matches!(ev, TerminalEvent::Started { .. }));
            runner.stop();
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(5), runner.events().recv())
                    .await
                    .expect("cancel timeout")
                    .expect("channel open");
                if let TerminalEvent::Finished { cancelled, .. } = ev {
                    assert!(cancelled);
                    break;
                }
            }
        });
        assert!(!runner.is_running());
    }
}
