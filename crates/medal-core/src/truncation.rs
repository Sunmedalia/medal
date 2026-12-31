//! 工具大输出截断与落盘保护（防止单次超大命令输出或读文件撑爆上下文窗口）。
//!
//! # 设计要点
//! - 按**安全 UTF-8 字符边界**执行“保留头部 70% + 尾部 30%”截断，绝不在多字节汉字中间切片 panic；
//! - 当配置了 `spill_dir` 时，自动将完整原始输出异步落盘并在 [`ToolOutputBlock::TruncatedNotice`]
//!   中附带文件路径，模型如有需要可用只读工具分段检索细节。

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use medal_protocol::{ToolCallId, ToolOutputBlock, ceil_char_boundary, floor_char_boundary};
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::ports::ToolOutput;

const MAX_SPILL_ID_BYTES: usize = 120;
const MAX_COLLISION_ATTEMPTS: usize = 1_000;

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
    // 先按原有的换行拼接规则计长，未超限时不分配合并字符串。
    let mut original_bytes = 0;
    for block in &output.content {
        if let ToolOutputBlock::Text { text } = block {
            original_bytes += usize::from(original_bytes > 0) + text.len();
        }
    }
    if original_bytes <= config.max_inline_bytes {
        return output;
    }

    // 单文本块（包括大型 diff）直接移动；多块只为余下的内容扩容一次。
    let mut combined = String::new();
    let mut non_text_blocks = Vec::new();
    for block in output.content {
        match block {
            ToolOutputBlock::Text { text } if combined.is_empty() => {
                combined = text;
                if !combined.is_empty() {
                    combined.reserve_exact(original_bytes - combined.len());
                }
            }
            ToolOutputBlock::Text { text } => {
                combined.push('\n');
                combined.push_str(&text);
            }
            other => non_text_blocks.push(other),
        }
    }
    debug_assert_eq!(combined.len(), original_bytes);
    let kept_text = slice_head_and_tail(&combined, config.max_inline_bytes);
    let kept_bytes = kept_text.len();

    let spill_path = match &config.spill_dir {
        Some(dir) => write_spill_file(dir, call_id, &combined).await,
        None => None,
    };

    drop(combined);
    let mut content = Vec::with_capacity(2 + non_text_blocks.len());
    content.push(ToolOutputBlock::Text { text: kept_text });
    content.push(ToolOutputBlock::TruncatedNotice {
        original_bytes,
        kept_bytes,
        spill_path,
    });
    content.extend(non_text_blocks);

    ToolOutput {
        content,
        is_error: output.is_error,
        delegated_usage: output.delegated_usage,
        todo_update: output.todo_update,
        sandbox_retry: output.sandbox_retry,
    }
}

fn slice_head_and_tail(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_owned();
    }

    let short_marker = "\n... [output truncated] ...\n";
    let base_budget = max_bytes.saturating_sub(short_marker.len());
    if base_budget < 16 {
        let end = floor_char_boundary(text, max_bytes);
        return text[..end].to_owned();
    }

    // 预留空间给带省略行/字节统计的标记（仅在预算充裕时展示详细信息）
    let detailed_reserve = if max_bytes >= 256 {
        96
    } else {
        short_marker.len()
    };
    let content_budget = max_bytes.saturating_sub(detailed_reserve);

    // 设计意图：保留前 70% 定位报错/开头摘要，保留后 30% 保留最终退出结果与栈尾。
    let head_target = (content_budget * 7) / 10;
    let tail_target = content_budget.saturating_sub(head_target);

    let head_end = snap_head_to_line_boundary(text, floor_char_boundary(text, head_target));
    let raw_tail_start = text.len().saturating_sub(tail_target);
    let tail_start =
        snap_tail_to_line_boundary(text, ceil_char_boundary(text, raw_tail_start)).max(head_end);

    let omitted = &text[head_end..tail_start];
    // `snap_head_to_line_boundary` 停在行尾 `\n` 之前，统计被省略内容时跳过该行分隔符避免多算 1 行/1 字节
    let omitted_body = omitted.strip_prefix('\n').unwrap_or(omitted);
    let omitted_bytes = omitted_body.len();
    let omitted_lines = omitted_body.bytes().filter(|&b| b == b'\n').count()
        + usize::from(!omitted_body.is_empty() && !omitted_body.ends_with('\n'));

    let detailed_marker = format!(
        "\n... [output truncated] (omitted {omitted_lines} lines, {omitted_bytes} bytes) ...\n"
    );
    let marker = if head_end + detailed_marker.len() + (text.len() - tail_start) <= max_bytes {
        detailed_marker.as_str()
    } else {
        short_marker
    };

    // 极端窄预算下兜底保证绝不超过 max_bytes
    let mut final_head_end = head_end;
    let mut final_tail_start = tail_start;
    if final_head_end + marker.len() + (text.len() - final_tail_start) > max_bytes {
        let avail = max_bytes.saturating_sub(marker.len());
        let h = (avail * 7) / 10;
        let t = avail.saturating_sub(h);
        final_head_end = floor_char_boundary(text, h);
        final_tail_start =
            ceil_char_boundary(text, text.len().saturating_sub(t)).max(final_head_end);
    }

    let mut result =
        String::with_capacity(final_head_end + marker.len() + (text.len() - final_tail_start));
    result.push_str(&text[..final_head_end]);
    result.push_str(marker);
    result.push_str(&text[final_tail_start..]);
    result
}

const LINE_SNAP_WINDOW_BYTES: usize = 256;

/// 优先在 `pos` 之前最多 256 字节内对齐到行尾 `\n`，避免代码行或 Diff 被拦腰截断。
fn snap_head_to_line_boundary(text: &str, pos: usize) -> usize {
    if pos == 0 || pos >= text.len() {
        return pos;
    }
    let window_start = floor_char_boundary(text, pos.saturating_sub(LINE_SNAP_WINDOW_BYTES));
    match text[window_start..pos].rfind('\n') {
        Some(rel_nl) if window_start + rel_nl > 0 => window_start + rel_nl,
        _ => pos,
    }
}

/// 优先在 `pos` 之后最多 256 字节内对齐到下一行起始，避免截断后半段出现残缺首行。
fn snap_tail_to_line_boundary(text: &str, pos: usize) -> usize {
    if pos == 0 || pos >= text.len() {
        return pos;
    }
    let window_end = ceil_char_boundary(
        text,
        pos.saturating_add(LINE_SNAP_WINDOW_BYTES).min(text.len()),
    );
    match text[pos..window_end].find('\n') {
        Some(rel_nl) if pos + rel_nl + 1 < text.len() => pos + rel_nl + 1,
        _ => pos,
    }
}

// UTF-8 字符边界定位统一委托 `medal_protocol::text`。

async fn write_spill_file(dir: &Path, call_id: &ToolCallId, content: &str) -> Option<String> {
    if let Err(err) = fs::create_dir_all(dir).await {
        tracing::warn!(dir = %dir.display(), error = %err, "failed to create tool spill directory");
        return None;
    }

    let mut safe_id = String::with_capacity(call_id.as_str().len().min(MAX_SPILL_ID_BYTES));
    for ch in call_id.as_str().chars() {
        if safe_id.len() >= MAX_SPILL_ID_BYTES {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            safe_id.push(ch);
        } else {
            safe_id.push('_');
        }
    }
    if safe_id.is_empty() {
        let _ = write!(safe_id, "tool_output");
    }

    for attempt in 0..=MAX_COLLISION_ATTEMPTS {
        let file_name = if attempt == 0 {
            format!("{safe_id}.txt")
        } else {
            format!("{safe_id}-{attempt}.txt")
        };
        let path = dir.join(file_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(content.as_bytes()).await {
                    tracing::warn!(path = %path.display(), error = %err, "failed to spill oversized tool output");
                    let _ = fs::remove_file(&path).await;
                    return None;
                }
                if let Err(err) = file.flush().await {
                    tracing::warn!(path = %path.display(), error = %err, "failed to flush spilled tool output");
                }
                return Some(path.display().to_string());
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "failed to create spill file");
                return None;
            }
        }
    }

    tracing::warn!(dir = %dir.display(), id = %safe_id, "exhausted spill filename collision suffixes");
    None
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
    async fn multiple_blocks_preserve_empty_text_separators_and_exact_limit() {
        let dir = tempdir().unwrap();
        let id = ToolCallId::new("multi").unwrap();
        let mut out = ToolOutput::text("");
        out.content
            .extend(["甲", "", "b", ""].map(ToolOutputBlock::text));
        let expected = "甲\n\nb\n";
        let mut config = TruncationConfig {
            max_inline_bytes: expected.len(),
            spill_dir: Some(dir.path().to_owned()),
        };
        assert_eq!(truncate_tool_output(out.clone(), &id, &config).await, out);
        config.max_inline_bytes -= 1;
        let result = truncate_tool_output(out, &id, &config).await;
        let ToolOutputBlock::TruncatedNotice {
            original_bytes,
            spill_path: Some(path),
            ..
        } = &result.content[1]
        else {
            panic!("missing spill notice");
        };
        assert_eq!(*original_bytes, expected.len());
        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), expected);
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

    #[tokio::test]
    async fn spill_avoids_overwriting_colliding_ids_caps_long_ids_and_keeps_non_text_blocks() {
        let dir = tempdir().unwrap();
        let config = TruncationConfig {
            max_inline_bytes: 120,
            spill_dir: Some(dir.path().to_path_buf()),
        };

        let id1 = ToolCallId::new("call/1").unwrap();
        let id2 = ToolCallId::new("call:1").unwrap();
        let out1 = ToolOutput {
            content: vec![
                ToolOutputBlock::text("A".repeat(300)),
                ToolOutputBlock::TruncatedNotice {
                    original_bytes: 999,
                    kept_bytes: 300,
                    spill_path: Some("upstream.txt".to_owned()),
                },
            ],
            is_error: false,
            delegated_usage: medal_protocol::TokenUsage::default(),
            todo_update: None,
            sandbox_retry: None,
        };
        let out2 = ToolOutput::text("B".repeat(300));

        let res1 = truncate_tool_output(out1, &id1, &config).await;
        let res2 = truncate_tool_output(out2, &id2, &config).await;

        assert_eq!(res1.content.len(), 3);
        let path1 = match &res1.content[1] {
            ToolOutputBlock::TruncatedNotice { spill_path, .. } => {
                spill_path.as_ref().unwrap().clone()
            }
            _ => panic!("expected TruncatedNotice"),
        };
        let path2 = match &res2.content[1] {
            ToolOutputBlock::TruncatedNotice { spill_path, .. } => {
                spill_path.as_ref().unwrap().clone()
            }
            _ => panic!("expected TruncatedNotice"),
        };
        assert_ne!(path1, path2);
        assert_eq!(
            tokio::fs::read_to_string(&path1).await.unwrap(),
            "A".repeat(300)
        );
        assert_eq!(
            tokio::fs::read_to_string(&path2).await.unwrap(),
            "B".repeat(300)
        );

        let long_id = ToolCallId::new("x".repeat(300)).unwrap();
        let res_long =
            truncate_tool_output(ToolOutput::text("C".repeat(300)), &long_id, &config).await;
        let long_path = match &res_long.content[1] {
            ToolOutputBlock::TruncatedNotice { spill_path, .. } => {
                spill_path.as_ref().unwrap().clone()
            }
            _ => panic!("expected TruncatedNotice"),
        };
        let file_name = std::path::Path::new(&long_path)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert!(file_name.len() <= 130);
        assert_eq!(
            tokio::fs::read_to_string(&long_path).await.unwrap(),
            "C".repeat(300)
        );
    }

    #[tokio::test]
    async fn truncation_snaps_to_line_boundaries_and_reports_omitted_lines() {
        let call_id = ToolCallId::new("call_lines").unwrap();
        let raw = (1..=60)
            .map(|i| format!("line-{i:03}: payload-text-for-line-boundary-check"))
            .collect::<Vec<_>>()
            .join("\n");
        let config = TruncationConfig {
            max_inline_bytes: 512,
            spill_dir: None,
        };
        let out = truncate_tool_output(ToolOutput::text(raw), &call_id, &config).await;
        let ToolOutputBlock::Text { text } = &out.content[0] else {
            panic!("expected truncated text block");
        };
        assert!(text.len() <= 512);
        assert!(text.contains("[output truncated]"));
        assert!(text.contains("omitted "));
        assert!(text.contains("lines,"));
        // 截断后每一保留行应以完整 line- 开头（不被拦腰切碎），且省略行数与实际一致（无 off-by-one）
        let mut kept_lines = 0usize;
        for line in text.lines() {
            if !line.starts_with("... [output truncated]") {
                assert!(
                    line.starts_with("line-"),
                    "expected snapped complete line, got: {line:?}"
                );
                kept_lines += 1;
            }
        }
        let expected_omitted = 60 - kept_lines;
        assert!(
            text.contains(&format!("omitted {expected_omitted} lines,")),
            "expected exact omitted line count {expected_omitted} in: {text}"
        );
    }
}
