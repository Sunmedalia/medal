//! 工具大输出截断与落盘保护（防止单次超大命令输出或读文件撑爆上下文窗口）。
//!
//! # 设计要点
//! - 按**安全 UTF-8 字符边界**执行“保留头部 70% + 尾部 30%”截断，绝不在多字节汉字中间切片 panic；
//! - 当配置了 `spill_dir` 时，自动将完整原始输出异步落盘并在 [`ToolOutputBlock::TruncatedNotice`]
//!   中附带文件路径，模型如有需要可用只读工具分段检索细节。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use medal_protocol::{ToolCallId, ToolOutputBlock};
use tokio::fs;

use crate::ports::ToolOutput;

/// 控制工具输出内联上限与落盘目录的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationConfig {
    /// 内联保留在模型上下文中的最大 UTF-8 字节数（默认 32 KiB）。
    pub max_inline_bytes: usize,
    /// 可选落盘目录；配置后完整原始输出会写入 `<spill_dir>/<call_id>.txt`。
    pub spill_dir: Option<PathBuf>,
}

impl Default for TruncationConfig {
    fn default() -> Self {
        Self {
            max_inline_bytes: 32 * 1024,
            spill_dir: None,
        }
    }
}

/// 对超出 [`TruncationConfig::max_inline_bytes`] 的工具输出执行截断与可选落盘保护。
pub async fn truncate_tool_output(
    output: ToolOutput,
    call_id: &ToolCallId,
    config: &TruncationConfig,
) -> ToolOutput {
    let mut combined = String::new();
    for block in &output.content {
        if let ToolOutputBlock::Text { text } = block {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(text);
        }
    }

    let original_bytes = combined.len();
    if original_bytes <= config.max_inline_bytes {
        return output;
    }

    let kept_text = slice_head_and_tail(&combined, config.max_inline_bytes);
    let kept_bytes = kept_text.len();

    let spill_path = match &config.spill_dir {
        Some(dir) => write_spill_file(dir, call_id, &combined).await,
        None => None,
    };

    ToolOutput {
        content: vec![
            ToolOutputBlock::Text { text: kept_text },
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            },
        ],
        is_error: output.is_error,
    }
}

fn slice_head_and_tail(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_owned();
    }

    let marker = "\n... [output truncated] ...\n";
    let content_budget = max_bytes.saturating_sub(marker.len());
    if content_budget < 16 {
        let end = floor_char_boundary(text, max_bytes);
        return text[..end].to_owned();
    }

    // 设计意图：保留前 70% 定位报错/开头摘要，保留后 30% 保留最终退出结果与栈尾。
    let head_target = (content_budget * 7) / 10;
    let tail_target = content_budget.saturating_sub(head_target);

    let head_end = floor_char_boundary(text, head_target);
    let raw_tail_start = text.len().saturating_sub(tail_target);
    let tail_start = ceil_char_boundary(text, raw_tail_start).max(head_end);

    let mut result = String::with_capacity(max_bytes);
    result.push_str(&text[..head_end]);
    result.push_str(marker);
    result.push_str(&text[tail_start..]);
    result
}

// 自研 UTF-8 字符边界定位函数，兼顾 Rust 1.88 MSRV（不依赖高版本标准库专属方法）。
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx;
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn ceil_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

async fn write_spill_file(dir: &Path, call_id: &ToolCallId, content: &str) -> Option<String> {
    if let Err(err) = fs::create_dir_all(dir).await {
        tracing::warn!(dir = %dir.display(), error = %err, "failed to create tool spill directory");
        return None;
    }

    let mut safe_id = String::with_capacity(call_id.as_str().len());
    for ch in call_id.as_str().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            safe_id.push(ch);
        } else {
            safe_id.push('_');
        }
    }
    if safe_id.is_empty() {
        let _ = write!(safe_id, "tool_output");
    }

    let path = dir.join(format!("{safe_id}.txt"));
    if let Err(err) = fs::write(&path, content.as_bytes()).await {
        tracing::warn!(path = %path.display(), error = %err, "failed to spill oversized tool output");
        return None;
    }

    Some(path.display().to_string())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn short_output_passes_through_unmodified() {
        let call_id = ToolCallId::new("call_short").unwrap();
        let out = ToolOutput::text("hello world");
        let res = truncate_tool_output(out.clone(), &call_id, &TruncationConfig::default()).await;
        assert_eq!(res, out);
    }

    #[tokio::test]
    async fn oversized_multibyte_output_truncates_safely_and_spills_to_disk() {
        let dir = tempdir().unwrap();
        let call_id = ToolCallId::new("call/zh:01").unwrap();
        let raw = "中文测试内容一行。".repeat(80);
        let original_len = raw.len();

        let config = TruncationConfig {
            max_inline_bytes: 200,
            spill_dir: Some(dir.path().to_path_buf()),
        };

        let out = truncate_tool_output(ToolOutput::text(raw.clone()), &call_id, &config).await;
        assert_eq!(out.content.len(), 2);

        match &out.content[0] {
            ToolOutputBlock::Text { text } => {
                assert!(text.len() <= 200);
                assert!(text.contains("[output truncated]"));
            }
            _ => panic!("expected truncated text block"),
        }

        match &out.content[1] {
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                assert_eq!(*original_bytes, original_len);
                assert!(*kept_bytes <= 200);
                let path = spill_path.as_ref().unwrap();
                let disk_content = tokio::fs::read_to_string(path).await.unwrap();
                assert_eq!(disk_content, raw);
            }
            _ => panic!("expected TruncatedNotice block"),
        }
    }
}
