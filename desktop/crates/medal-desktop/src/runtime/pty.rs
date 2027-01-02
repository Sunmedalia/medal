//! Persistent local shell. Blocking reads, writes and child reaping run off the GPUI thread.
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(Clone)]
pub(crate) struct ShellInput(Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>>);

impl ShellInput {
    fn new(tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self(Arc::new(Mutex::new(Some(tx))))
    }

    pub(crate) fn send(&self, data: Vec<u8>) -> Result<(), mpsc::SendError<Vec<u8>>> {
        let guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(tx) => tx.send(data),
            None => Err(mpsc::SendError(data)),
        }
    }

    fn close(&self) {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = guard.take();
    }
}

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

pub(crate) struct Shell {
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    stop_flag: Arc<AtomicBool>,
    pub(crate) input: ShellInput,
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.reap();
    }
}

impl Shell {
    pub(crate) fn reap(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        // Close the input sender first so the writer thread exits and drops its cloned master fd.
        self.input.close();
        let _ = self.master.take();
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            let pgid = child.process_id();
            #[cfg(unix)]
            if let Some(pid) = pgid {
                // The PTY child is the session & process-group leader (`pgid == pid`). Signal its
                // foreground process group with SIGHUP so grandchild commands release the slave PTY.
                let _ = std::process::Command::new("/bin/kill")
                    .args(["-HUP", "--", &format!("-{pid}")])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            let _ = child.kill();
            std::thread::spawn(move || {
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                }
                let _ = child.wait();
            });
        }
    }

    pub(crate) fn start(root: &Path) -> Result<(Self, async_channel::Receiver<Vec<u8>>), String> {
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
        Self::spawn(command)
    }

    pub(crate) fn spawn(
        command: CommandBuilder,
    ) -> Result<(Self, async_channel::Receiver<Vec<u8>>), String> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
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

        let (input, rx) = mpsc::channel::<Vec<u8>>();
        let (tx, output) = async_channel::bounded(32);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let writer_stop = Arc::clone(&stop_flag);
        let reader_stop = Arc::clone(&stop_flag);

        std::thread::spawn(move || {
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
        std::thread::spawn(move || {
            let mut buf = [0; 16384];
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
        Ok((
            Self {
                master: Some(pair.master),
                child: Some(child),
                stop_flag,
                input: ShellInput::new(input),
            },
            output,
        ))
    }

    pub(crate) fn resize(&self, rows: u16, cols: u16) {
        let Some(master) = &self.master else {
            return;
        };
        if let Err(e) = master.resize(PtySize {
            rows,
            cols,
            ..PtySize::default()
        }) {
            tracing::warn!("PTY resize failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interactive_shell_preserves_directory_and_reads_stdin() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-i");
        let (shell, output) = Shell::spawn(cmd).unwrap();
        shell.resize(31, 91);
        shell.input.send(b"cd / && read answer\rmedal\rprintf 'result=%s:%s:' \"$PWD\" \"$answer\"; stty size; exit\r".to_vec()).unwrap();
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
}
