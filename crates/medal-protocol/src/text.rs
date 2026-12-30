//! 跨 crate 共享的 UTF-8 安全字符边界定位、头尾截断与单行空白折叠预览工具。
//!
//! # 设计定位
//! 统一替代此前散落在 `medal-core`、`medal-store`、`medal-tools`、`medal-tui` 与 `medal-cli`
//! 中的重复实现，保证多字节 UTF-8（含中文与 Emoji）在任意预算下绝不因错误切片触发 panic。

use crate::message::ContentBlock;

/// 向下对齐至不超过 `idx` 的合法 UTF-8 字符边界（兼容 Rust 1.88 MSRV）。
pub fn floor_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx;
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// 向上对齐至不小于 `idx` 的合法 UTF-8 字符边界（兼容 Rust 1.88 MSRV）。
pub fn ceil_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

/// 按最大 UTF-8 字节数安全截取字符串前缀，并返回 `(前缀切片, 是否发生截断)`。
pub fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let end = floor_char_boundary(text, max_bytes);
    (&text[..end], true)
}

/// 按 70% 头部 + 30% 尾部比例在 UTF-8 字符边界安全截断文本并插入 `marker`。
///
/// 当剩余预算过窄（不足 `marker.len() + 16`）时退化为安全前缀截断，保证输出字节数
/// 严格不超过 `max_bytes`。
pub fn truncate_utf8_head_tail(text: &str, max_bytes: usize, marker: &str) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let budget = max_bytes.saturating_sub(marker.len());
    if budget < 16 {
        let end = floor_char_boundary(text, max_bytes);
        return text[..end].to_owned();
    }

    let head_target = (budget * 7) / 10;
    let tail_target = budget.saturating_sub(head_target);

    let head_end = floor_char_boundary(text, head_target);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_target)).max(head_end);

    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(marker);
    out.push_str(&text[tail_start..]);
    out
}

/// 将任意空白（含换行与制表符）折叠为单个空格并按 Unicode 标量数截断至 `max_chars`，
/// 超长时追加 `"..."`。
pub fn collapse_whitespace_preview(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut need_space = false;
    let mut truncated = false;

    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                need_space = true;
            }
            continue;
        }
        if need_space {
            if count >= max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            need_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }

    if truncated {
        out.push_str("...");
    }
    out
}

/// 提取内容块列表中首个非空白 [`ContentBlock::Text`] 的单行折叠预览；若仅包含多模态附件则返回简洁标签。
pub fn first_text_preview(blocks: &[ContentBlock], max_chars: usize) -> Option<String> {
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            let preview = collapse_whitespace_preview(text, max_chars);
            if !preview.is_empty() {
                return Some(preview);
            }
        }
    }
    for block in blocks {
        match block {
            ContentBlock::Image { media_type, .. } => {
                return Some(format!("[image: {media_type}]"));
            }
            ContentBlock::Document {
                title, media_type, ..
            } => {
                let label = title.as_deref().unwrap_or(media_type.as_str());
                return Some(format!("[document: {label}]"));
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_boundaries_and_head_tail_handle_multibyte_utf8() {
        let s = "你好世界rust🚀";
        assert_eq!(floor_char_boundary(s, 1), 0);
        assert_eq!(floor_char_boundary(s, 3), 3);
        assert_eq!(ceil_char_boundary(s, 1), 3);
        assert_eq!(ceil_char_boundary(s, 99), s.len());

        let (prefix, cut) = truncate_utf8_prefix(s, 5);
        assert_eq!(prefix, "你");
        assert!(cut);

        let long = "中文段落测试内容。".repeat(20);
        let truncated = truncate_utf8_head_tail(&long, 80, "\n...\n");
        assert!(truncated.len() <= 80);
        assert!(truncated.contains("\n...\n"));
    }

    #[test]
    fn collapses_whitespace_and_truncates_by_chars() {
        assert_eq!(
            collapse_whitespace_preview("  hello\n\t  world  ", 20),
            "hello world"
        );
        assert_eq!(
            collapse_whitespace_preview("你好   世界\n测试", 4),
            "你好 世..."
        );
        assert_eq!(collapse_whitespace_preview("   \n\t ", 10), "");
    }
}
