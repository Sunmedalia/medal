use medal_protocol::{TokenUsage, ToolOutputBlock};

use super::ToolOutput;

#[test]
fn tool_output_preview_normalizes_whitespace_and_truncates_utf8_cleanly() {
    let empty = ToolOutput::text("   \n\t  ");
    assert_eq!(empty.preview(10), "");
    assert_eq!(empty.preview(0), "");

    let spaced = ToolOutput {
        content: vec![
            ToolOutputBlock::text("  hello \n  world "),
            ToolOutputBlock::TruncatedNotice {
                original_bytes: 100,
                kept_bytes: 20,
                spill_path: None,
            },
        ],
        is_error: false,
        delegated_usage: TokenUsage::default(),
        todo_update: None,
        sandbox_retry: None,
    };
    assert_eq!(spaced.preview(11), "hello world...");
    assert_eq!(spaced.preview(5), "hello...");

    let exact = ToolOutput::text("  你好世界  ");
    assert_eq!(exact.preview(4), "你好世界");
    assert_eq!(exact.preview(3), "你好世...");
    assert_eq!(exact.preview(0), "...");
}

#[test]
fn tool_output_display_text_preserves_lines_and_truncates_utf8_safely() {
    assert_eq!(ToolOutput::text("  \n ").display_text(100), None);
    assert_eq!(ToolOutput::text("hello").display_text(0), None);

    let multi = ToolOutput {
        content: vec![
            ToolOutputBlock::text("line 1\nline 2"),
            ToolOutputBlock::TruncatedNotice {
                original_bytes: 200,
                kept_bytes: 50,
                spill_path: Some("/tmp/spill.txt".to_owned()),
            },
        ],
        is_error: false,
        delegated_usage: TokenUsage::default(),
        todo_update: None,
        sandbox_retry: None,
    };
    let full = multi.display_text(1024).unwrap();
    assert!(full.contains("line 1\nline 2"));
    assert!(full.contains("spilled to /tmp/spill.txt"));

    let cjk = ToolOutput::text("你好世界和平".repeat(10));
    let capped = cjk.display_text(40).unwrap();
    assert!(capped.ends_with("... [truncated for display]"));

    // 极小 max_bytes（<= suffix.len()）不应返回空字符串 Some("")，且严守字节上限
    let ascii_long = ToolOutput::text("abcdefghijklmnopqrstuvwxyz0123456789");
    let tiny_ascii = ascii_long.display_text(10).unwrap();
    assert_eq!(tiny_ascii, "abcdefghij");
    assert!(tiny_ascii.len() <= 10);

    assert_eq!(ToolOutput::text("你好世界").display_text(2), None);
    let tiny_cjk = cjk.display_text(5).unwrap();
    assert_eq!(tiny_cjk, "你");
    assert!(tiny_cjk.len() <= 5);
}
