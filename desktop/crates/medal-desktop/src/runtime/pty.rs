//! Persistent local shell. Blocking reads, writes and child reaping run off the GPUI thread.
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc;

fn preferred_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && std::path::Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/sh".to_owned())
}

pub(crate) struct Shell {
    master: Box<dyn MasterPty + Send>,
    child: Option<Box<dyn Child + Send + Sync>>,
    pub(crate) input: mpsc::Sender<Vec<u8>>,
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.reap();
    }
}

impl Shell {
    pub(crate) fn reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            std::thread::spawn(move || {
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                }
                let _ = child.wait();
            });
        }
    }
    pub(crate) fn start(root: &Path) -> Result<(Self, async_channel::Receiver<Vec<u8>>), String> {
        let mut command = CommandBuilder::new(preferred_user_shell());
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

        std::thread::spawn(move || {
            for data in rx {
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
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send_blocking(buf[..n].to_vec()).is_err() {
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
                master: pair.master,
                child: Some(child),
                input,
            },
            output,
        ))
    }

    pub(crate) fn resize(&self, rows: u16, cols: u16) {
        if let Err(e) = self.master.resize(PtySize {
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
