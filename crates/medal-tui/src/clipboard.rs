//! 终端剪贴板写入模块：支持 OSC 52（含 `tmux` DCS 透传）与本地原生剪贴板命令回退。

use std::io::{self, Write};
use std::process::{Command, Stdio};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

use crate::error::TuiError;

/// OSC 52 单次安全负载上限（74 KiB 原文对应 ~100 KiB Base64，兼容常见终端与 tmux 缓冲上限）。
const MAX_OSC52_BYTES: usize = 74 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 剪贴板写入实际采用的通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMethod {
    /// 通过操作系统原生剪贴板工具写入（`pbcopy` / `wl-copy` / `xclip` / `xsel`）。
    Native,
    /// 通过终端 OSC 52 转义序列写入（支持 SSH 远端与 `tmux` DCS 透传）。
    Osc52,
}

/// 将文本编码为标准 OSC 52 或 `tmux` DCS 透传转义序列。
///
/// 超过 `74 KiB` 的文本会按 UTF-8 字符边界安全截断，避免终端解析器丢弃整帧。
pub fn encode_osc52(text: &str, tmux_passthrough: bool) -> String {
    let payload = truncate_utf8_bytes(text, MAX_OSC52_BYTES);
    let encoded = BASE64_STANDARD.encode(payload.as_bytes());
    if tmux_passthrough {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    }
}

/// 检测当前环境是否运行在 `tmux` 复用器内。
pub fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

/// 检测当前环境是否处于 SSH 远程会话内。
pub fn in_ssh_session() -> bool {
    std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
}

/// 将 OSC 52 序列直接写入指定输出流并刷新。
pub fn write_osc52<W: Write>(
    writer: &mut W,
    text: &str,
    tmux_passthrough: bool,
) -> Result<(), TuiError> {
    let seq = encode_osc52(text, tmux_passthrough);
    writer.write_all(seq.as_bytes())?;
    writer.flush()?;
    Ok(())
}

/// 将文本复制到系统剪贴板。
///
/// - 在 SSH 会话中优先发送 OSC 52（确保到达本机剪贴板）；
/// - 在本地会话中优先尝试原生剪贴板工具（macOS `pbcopy`；Linux `wl-copy` / `xclip` / `xsel`），
///   失败或不可用时自动回退至终端 OSC 52 转义序列。
pub fn copy_to_clipboard(text: &str) -> Result<ClipboardMethod, TuiError> {
    let tmux = in_tmux();
    if in_ssh_session() {
        let mut stdout = io::stdout();
        write_osc52(&mut stdout, text, tmux)?;
        return Ok(ClipboardMethod::Osc52);
    }

    if try_copy_native(text) {
        return Ok(ClipboardMethod::Native);
    }

    let mut stdout = io::stdout();
    write_osc52(&mut stdout, text, tmux)?;
    Ok(ClipboardMethod::Osc52)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn try_copy_native(text: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        run_clipboard_cmd("pbcopy", &[], text)
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            && run_clipboard_cmd("wl-copy", &[], text)
        {
            return true;
        }
        if run_clipboard_cmd("xclip", &["-selection", "clipboard"], text) {
            return true;
        }
        run_clipboard_cmd("xsel", &["--clipboard", "--input"], text)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = text;
        false
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_clipboard_cmd(program: &str, args: &[&str], text: &str) -> bool {
    run_clipboard_cmd_with_timeout(program, args, text, CLIPBOARD_CMD_TIMEOUT)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_clipboard_cmd_with_timeout(
    program: &str,
    args: &[&str],
    text: &str,
    timeout: Duration,
) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(text.as_bytes()).is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(CLIPBOARD_POLL_INTERVAL.min(remaining));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_standard_and_tmux_osc52_sequences() {
        let std_seq = encode_osc52("hello world", false);
        assert_eq!(std_seq, "\x1b]52;c;aGVsbG8gd29ybGQ=\x07");

        let tmux_seq = encode_osc52("hello world", true);
        assert_eq!(
            tmux_seq,
            "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8gd29ybGQ=\x07\x1b\\"
        );

        let mut buf = Vec::new();
        write_osc52(&mut buf, "你好", false).unwrap();
        let expected = format!(
            "\x1b]52;c;{}\x07",
            BASE64_STANDARD.encode("你好".as_bytes())
        );
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }

    #[test]
    fn truncates_oversized_osc52_payload_on_utf8_boundary() {
        let huge = "界".repeat(MAX_OSC52_BYTES);
        let seq = encode_osc52(&huge, false);
        assert!(seq.starts_with("\x1b]52;c;"));
        assert!(seq.ends_with('\x07'));
        let b64 = &seq["\x1b]52;c;".len()..seq.len() - 1];
        let decoded = BASE64_STANDARD.decode(b64).unwrap();
        assert!(decoded.len() <= MAX_OSC52_BYTES);
        assert!(std::str::from_utf8(&decoded).is_ok());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn clipboard_cmd_kills_wedged_child_after_timeout() {
        let start = Instant::now();
        let ok = run_clipboard_cmd_with_timeout("sleep", &["10"], "hi", Duration::from_millis(60));
        assert!(!ok);
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
