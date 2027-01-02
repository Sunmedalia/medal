//! Zero-`unsafe` macOS desktop notifications via `/usr/bin/osascript`.
//!
//! Notifications are dispatched on a detached background OS thread so the GPUI
//! foreground thread never blocks on `AppleScript` startup or Notification Center IPC.

/// Maximum character length retained for desktop notification titles.
pub const MAX_NOTIFICATION_TITLE_CHARS: usize = 120;
/// Maximum character length retained for desktop notification bodies.
pub const MAX_NOTIFICATION_BODY_CHARS: usize = 240;

/// Sanitize arbitrary text for single-line desktop notifications.
///
/// Replaces line breaks and tabs with spaces, strips all remaining Unicode control
/// characters, collapses consecutive whitespace, trims ends, and truncates safely
/// at a UTF-8 character boundary to `max_chars` characters.
pub fn sanitize_notification_text(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_was_space = true;

    for ch in raw.chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' | '\u{000B}' | '\u{000C}' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        };
        let Some(c) = mapped else {
            continue;
        };

        if c.is_whitespace() {
            if !prev_was_space {
                cleaned.push(' ');
                prev_was_space = true;
            }
        } else {
            cleaned.push(c);
            prev_was_space = false;
        }
    }

    let trimmed = cleaned.trim();
    let char_count = trimmed.chars().count();
    if char_count <= max_chars {
        return trimmed.to_owned();
    }

    if max_chars == 1 {
        return "…".to_owned();
    }

    let mut out = String::new();
    for ch in trimmed.chars().take(max_chars - 1) {
        out.push(ch);
    }
    let truncated = out.trim_end().to_owned();
    format!("{truncated}…")
}

/// Escape an arbitrary string for inclusion inside an `AppleScript` double-quoted string literal.
///
/// Strips control characters and newlines first so untrusted model/tool output cannot
/// break out of the `AppleScript` string literal or inject additional statements.
pub fn escape_applescript_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Build the safe `AppleScript` `display notification` command string for `title` and `body`.
pub fn build_display_notification_script(title: &str, body: &str) -> String {
    let safe_title = sanitize_notification_text(title, MAX_NOTIFICATION_TITLE_CHARS);
    let safe_body = sanitize_notification_text(body, MAX_NOTIFICATION_BODY_CHARS);
    let title_literal = escape_applescript_string(if safe_title.is_empty() {
        "Medal"
    } else {
        &safe_title
    });
    let body_literal = escape_applescript_string(&safe_body);
    format!("display notification \"{body_literal}\" with title \"{title_literal}\"")
}

/// Maximum wall-clock time allowed for `/usr/bin/osascript` before killing the child process.
#[cfg(any(target_os = "macos", test))]
const OSASCRIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(any(target_os = "macos", test))]
fn wait_child_with_timeout(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Dispatch a macOS desktop notification without blocking the UI thread.
///
/// On macOS this invokes `/usr/bin/osascript` passing sanitized title/body via `argv`
/// (never string-interpolating untrusted input into `AppleScript` source) on a bounded
/// pool of background threads with a hard timeout so hung Notification Center IPC can
/// never wedge the worker pool. On non-macOS targets this is a safe no-op.
pub fn send_desktop_notification(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const MAX_INFLIGHT_NOTIFICATIONS: usize = 4;
        static INFLIGHT: AtomicUsize = AtomicUsize::new(0);

        struct SlotGuard;
        impl Drop for SlotGuard {
            fn drop(&mut self) {
                INFLIGHT.fetch_sub(1, Ordering::AcqRel);
            }
        }

        loop {
            let cur = INFLIGHT.load(Ordering::Acquire);
            if cur >= MAX_INFLIGHT_NOTIFICATIONS {
                tracing::debug!("dropping desktop notification: osascript worker cap reached");
                return;
            }
            if INFLIGHT
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }

        let safe_title = sanitize_notification_text(title, MAX_NOTIFICATION_TITLE_CHARS);
        let title_arg = if safe_title.is_empty() {
            "Medal".to_owned()
        } else {
            safe_title
        };
        let body_arg = sanitize_notification_text(body, MAX_NOTIFICATION_BODY_CHARS);

        let spawn_result = std::thread::Builder::new()
            .name("medal-notify".to_owned())
            .spawn(move || {
                let _guard = SlotGuard;
                let mut child = match std::process::Command::new("/usr/bin/osascript")
                    .args([
                        "-e",
                        "on run argv",
                        "-e",
                        "display notification (item 1 of argv) with title (item 2 of argv)",
                        "-e",
                        "end run",
                        "--",
                    ])
                    .arg(&body_arg)
                    .arg(&title_arg)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(child) => child,
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to invoke osascript for notification");
                        return;
                    }
                };
                match wait_child_with_timeout(&mut child, OSASCRIPT_TIMEOUT) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tracing::debug!(
                            timeout_secs = OSASCRIPT_TIMEOUT.as_secs(),
                            "killed hung osascript notification subprocess"
                        );
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        tracing::debug!(error = %err, "failed waiting on osascript notification");
                    }
                }
            });
        if let Err(err) = spawn_result {
            INFLIGHT.fetch_sub(1, Ordering::AcqRel);
            tracing::debug!(error = %err, "failed to spawn notification thread");
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (title, body);
    }
}

/// Backwards-compatible alias for [`send_desktop_notification`].
pub fn notify_user(title: &str, body: &str) {
    send_desktop_notification(title, body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_backslashes_quotes_and_strips_control_chars() {
        let malicious = "hello \"world\" \\ path\n\r\t\0\x07do shell script \"id\"";
        let escaped = escape_applescript_string(malicious);
        assert_eq!(
            escaped,
            "hello \\\"world\\\" \\\\ path   do shell script \\\"id\\\""
        );
        assert!(!escaped.contains('\n'));
        assert!(!escaped.contains('\r'));
        assert!(!escaped.contains('\0'));
        assert!(!escaped.contains('\x07'));
    }

    #[test]
    fn sanitizes_whitespace_control_chars_and_truncates_utf8_safely() {
        let raw = "  Line 1\n\n\tLine 2 \u{0000}\u{001B}[31m中文测试🚀  ";
        assert_eq!(
            sanitize_notification_text(raw, 100),
            "Line 1 Line 2 [31m中文测试🚀"
        );

        let truncated = sanitize_notification_text("中文测试🚀结束", 5);
        assert_eq!(truncated, "中文测试…");
        assert_eq!(truncated.chars().count(), 5);

        assert_eq!(sanitize_notification_text("abcdef", 1), "…");
        assert_eq!(sanitize_notification_text("abcdef", 0), "");
    }

    #[test]
    fn builds_valid_applescript_notification_command() {
        let script = build_display_notification_script(
            "Approval Required",
            "Allow `shell_exec` \"cargo test\" in C:\\repo?\nNext line",
        );
        assert_eq!(
            script,
            "display notification \"Allow `shell_exec` \\\"cargo test\\\" in C:\\\\repo? Next line\" with title \"Approval Required\""
        );

        let fallback_title = build_display_notification_script("   \n\t ", "Turn complete");
        assert_eq!(
            fallback_title,
            "display notification \"Turn complete\" with title \"Medal\""
        );
    }

    #[test]
    fn wait_child_with_timeout_kills_hung_subprocess() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let start = std::time::Instant::now();
        let res = wait_child_with_timeout(&mut child, std::time::Duration::from_millis(80))
            .expect("wait");
        assert!(res.is_none(), "expected sleep subprocess to time out");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "timeout wait took too long: {:?}",
            start.elapsed()
        );
    }
}
