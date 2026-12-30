use tempfile::tempdir;

use super::*;

#[test]
fn parses_slash_shell_escape_and_prompts() {
    assert_eq!(
        parse_user_input("  /Model   gpt-6.3-astra "),
        ParsedInput::Slash {
            name: "model".to_owned(),
            args: "gpt-6.3-astra".to_owned(),
        }
    );
    assert_eq!(
        parse_user_input("!git status -sb"),
        ParsedInput::ShellEscape {
            command: "git status -sb".to_owned(),
        }
    );
    assert_eq!(
        parse_user_input("check @Cargo.toml"),
        ParsedInput::Prompt {
            raw: "check @Cargo.toml".to_owned(),
        }
    );
}

#[test]
fn expands_at_mentions_safely_and_ignores_emails_and_escapes() {
    let root = tempdir().unwrap();
    let ws = root.path().join("ws");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    std::fs::write(ws.join("src/lib.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(ws.join("bin.dat"), b"\x00\x01\x02").unwrap();
    std::fs::write(outside.join("secret.txt"), "top secret").unwrap();

    let prompt = "Review @src/lib.rs, contact dev@example.com, skip @bin.dat, reject @../outside/secret.txt and list @src";
    let expanded = expand_at_mentions(prompt, &ws);

    assert!(expanded.final_prompt.contains("<file path=\"src/lib.rs\">"));
    assert!(expanded.final_prompt.contains("pub fn ok() -> u8 { 1 }"));
    assert!(expanded.final_prompt.contains("<directory path=\"src\">"));
    assert!(expanded.final_prompt.contains("lib.rs"));
    assert!(!expanded.final_prompt.contains("top secret"));
    assert_eq!(expanded.attachments.len(), 2);
    assert!(
        expanded
            .warnings
            .iter()
            .any(|w| w.contains("binary") && w.contains("bin.dat"))
    );
    assert!(
        expanded
            .warnings
            .iter()
            .any(|w| w.contains("blocked") && w.contains("secret.txt"))
    );
}

#[test]
fn expands_cjk_punctuation_backticks_and_line_ranges() {
    let root = tempdir().unwrap();
    let ws = root.path().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        "line 1\nline 2\nline 3\nline 4\nline 5\n",
    )
    .unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();

    // CJK punctuation + surrounding backticks + no space after CJK char
    let prompt = "请帮我看看@src/lib.rs，还有（`@src/main.rs`）！邮箱 test@example.com 不应误伤。";
    let expanded = expand_at_mentions(prompt, &ws);
    assert_eq!(expanded.attachments.len(), 2);
    assert!(expanded.final_prompt.contains("<file path=\"src/lib.rs\">"));
    assert!(
        expanded
            .final_prompt
            .contains("<file path=\"src/main.rs\">")
    );
    assert_eq!(expanded.warnings, Vec::<String>::new());

    // Inclusive 1-based line range (@path:2-4) and single line (@path:5)
    let range_prompt = "检查 `@src/lib.rs:2-4`，并核对@src/lib.rs:5。";
    let range_expanded = expand_at_mentions(range_prompt, &ws);
    assert_eq!(range_expanded.attachments.len(), 2);
    assert_eq!(range_expanded.attachments[0].display_path, "src/lib.rs:2-4");
    assert_eq!(range_expanded.attachments[1].display_path, "src/lib.rs:5");
    assert!(
        range_expanded
            .final_prompt
            .contains("<file path=\"src/lib.rs\" lines=\"2-4\">")
    );
    assert!(range_expanded.final_prompt.contains("   2 | line 2"));
    assert!(range_expanded.final_prompt.contains("   4 | line 4"));
    assert!(!range_expanded.final_prompt.contains("   1 | line 1"));
    assert!(
        range_expanded
            .final_prompt
            .contains("<file path=\"src/lib.rs\" lines=\"5\">")
    );
    assert!(range_expanded.final_prompt.contains("   5 | line 5"));

    // Out of bounds range warns cleanly
    let oob = expand_at_mentions("看 @src/lib.rs:100-120", &ws);
    assert_eq!(oob.attachments.len(), 0);
    assert!(oob.warnings.iter().any(|w| w.contains("out of bounds")));
}

#[cfg(unix)]
#[tokio::test]
async fn local_shell_captured_bounds_large_output_and_cleans_up_pgid_on_cancel() {
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::shell::MAX_CAPTURED_SHELL_BYTES;
    use crate::error::CliError;

    let dir = tempdir().unwrap();

    // 1. Bounded streaming capture on > 2 MiB output finishes without OOM and truncates cleanly
    let (code, output) = run_local_shell_captured_with_cancel(
        "dd if=/dev/zero bs=1024 count=2500 2>/dev/null | tr '\\0' 'A'",
        dir.path(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(code, 0);
    assert!(output.len() <= MAX_CAPTURED_SHELL_BYTES + 64);
    assert!(output.contains("[output truncated]"));

    // 2. Cancelling a shell with a background grandchild exits promptly without hanging
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let res = run_local_shell_captured_with_cancel("sleep 30 & wait", dir.path(), cancel).await;
    assert!(matches!(res, Err(CliError::Interrupted)));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "cancellation should kill the entire process group promptly"
    );
}
