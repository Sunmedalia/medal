//! 终端用户输入解析、`@path` 工作区文件引用展开与 `!cmd` 本地 Shell 快捷执行。
//!
//! # 安全边界
//! - 所有 `@file` / `@dir` 候选路径必须经过 [`medal_sandbox::WorkspacePathGuard`] 校验，
//!   彻底阻断 `../` 越界与软链接逃逸读取；
//! - 严格区分行首/空白后的 `@path` 与普通邮箱 `user@example.com` 或 Rust 属性；
//! - 限制单文件 64 KiB、单次展开总量 256 KiB 与目录最多 200 条目，跳过二进制文件。

mod attachments;
mod shell;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use medal_protocol::ContentBlock;
use medal_sandbox::WorkspacePathGuard;

use attachments::{
    append_directory_attachment, append_file_attachment, append_file_range_attachment,
    resolve_existing_candidate, try_append_multimodal_attachment,
};

// 读取时就限制内存，额外一个字节用于区分恰好达到上限与需要截断。
pub(crate) use medal_app::memory::read_text_prefix;
pub use shell::{run_local_shell, run_local_shell_captured, run_local_shell_captured_with_cancel};

const MAX_AT_TOTAL_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LineRange {
    start: usize,
    end: usize,
}

impl LineRange {
    fn format_suffix(self) -> String {
        if self.start == self.end {
            format!("{}", self.start)
        } else {
            format!("{}-{}", self.start, self.end)
        }
    }
}

/// 对单行或整段用户终端输入的分类解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedInput {
    /// 以 `/` 开头的斜杠命令（`name` 已去掉前导 `/` 并小写规范化）。
    Slash {
        /// 规范化后的命令名（例如 `"model"`、`"git:commit"`）。
        name: String,
        /// 紧随命令名之后的原始参数串（已去除首尾空白）。
        args: String,
    },
    /// 以 `!` 开头的本地 Shell 逃逸指令（在本地执行，不送入 LLM 上下文）。
    ShellEscape {
        /// 去掉前导 `!` 后的待执行命令串。
        command: String,
    },
    /// 发送给智能体推理的普通文本提示。
    Prompt {
        /// 保留多行缩进但已去除首尾空白的原始提示文本。
        raw: String,
    },
}

/// 将用户原始输入分类为斜杠命令、本地 Shell 快捷执行或模型对话提示。
pub fn parse_user_input(raw: &str) -> ParsedInput {
    let trimmed = raw.trim();
    if let Some(after_slash) = trimmed.strip_prefix('/') {
        let mut parts = after_slash.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let args = parts
            .next()
            .map_or_else(String::new, |s| s.trim().to_owned());
        return ParsedInput::Slash { name, args };
    }
    if let Some(cmd) = trimmed.strip_prefix('!') {
        return ParsedInput::ShellEscape {
            command: cmd.trim().to_owned(),
        };
    }
    ParsedInput::Prompt {
        raw: trimmed.to_owned(),
    }
}

/// 经 `@path` 展开后的单个附件摘要（供终端提示用户已附带的文件/目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedItem {
    /// 相对于工作区根目录的规范路径展示文本。
    pub display_path: String,
    /// 是否为目录清单。
    pub is_dir: bool,
    /// 附加进提示词的正文字节数。
    pub bytes: usize,
    /// 是否因体量上限而被截断。
    pub truncated: bool,
}

/// `@path` 引用展开结果（同时支持纯文本文件、目录清单与多模态图片/PDF/Notebook 附件）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExpandedPrompt {
    /// 附加了 `<file>` / `<directory>` 上下文块后的最终文本提示词。
    pub final_prompt: String,
    /// 通过 `@screenshot.png` / `@paper.pdf` / `@demo.ipynb` 展开出的多模态内容块。
    pub media_blocks: Vec<ContentBlock>,
    /// 本次成功附着的文件与目录清单。
    pub attachments: Vec<AttachedItem>,
    /// 遇到越界、二进制或超限时产生的安全警告（不会阻断提示提交）。
    pub warnings: Vec<String>,
}

impl ExpandedPrompt {
    /// 将展开后的文本提示词与多模态附件组装为可直接提交给运行时的 [`ContentBlock`] 列表。
    pub fn into_content_blocks(self) -> Vec<ContentBlock> {
        let mut blocks = Vec::with_capacity(1 + self.media_blocks.len());
        if !self.final_prompt.is_empty() || self.media_blocks.is_empty() {
            blocks.push(ContentBlock::text(self.final_prompt));
        }
        blocks.extend(self.media_blocks);
        blocks
    }
}

struct MentionAccum {
    attachments: Vec<AttachedItem>,
    media_blocks: Vec<ContentBlock>,
    warnings: Vec<String>,
    appendix: String,
    total_bytes: usize,
    total_media_bytes: usize,
}

impl MentionAccum {
    fn new() -> Self {
        Self {
            attachments: Vec::new(),
            media_blocks: Vec::new(),
            warnings: Vec::new(),
            appendix: String::new(),
            total_bytes: 0,
            total_media_bytes: 0,
        }
    }

    fn attach_resolved(
        &mut self,
        candidate_rel: &Path,
        display_path: &str,
        raw_token: &str,
        line_range: Option<LineRange>,
    ) {
        if candidate_rel.is_dir() {
            if line_range.is_some() {
                self.warnings.push(format!(
                    "ignored line range on directory '@{raw_token}'; attaching directory listing"
                ));
            }
            if self.total_bytes >= MAX_AT_TOTAL_BYTES {
                self.warnings.push(format!(
                    "skipped '@{raw_token}': attachment budget ({MAX_AT_TOTAL_BYTES} bytes) reached"
                ));
                return;
            }
            append_directory_attachment(
                candidate_rel,
                display_path,
                &mut self.appendix,
                &mut self.attachments,
                &mut self.total_bytes,
            );
        } else if candidate_rel.is_file() {
            if line_range.is_none()
                && try_append_multimodal_attachment(
                    candidate_rel,
                    display_path,
                    &mut self.appendix,
                    &mut self.media_blocks,
                    &mut self.attachments,
                    &mut self.warnings,
                    &mut self.total_bytes,
                    &mut self.total_media_bytes,
                )
            {
                return;
            }
            if self.total_bytes >= MAX_AT_TOTAL_BYTES {
                self.warnings.push(format!(
                    "skipped '@{raw_token}': attachment budget ({MAX_AT_TOTAL_BYTES} bytes) reached"
                ));
                return;
            }
            if let Some(range) = line_range {
                append_file_range_attachment(
                    candidate_rel,
                    display_path,
                    range,
                    &mut self.appendix,
                    &mut self.attachments,
                    &mut self.warnings,
                    &mut self.total_bytes,
                );
            } else {
                append_file_attachment(
                    candidate_rel,
                    display_path,
                    &mut self.appendix,
                    &mut self.attachments,
                    &mut self.warnings,
                    &mut self.total_bytes,
                );
            }
        }
    }
}

/// 扫描并展开提示词中合法的 `@path` / `@"path with spaces"` 工作区引用。
pub fn expand_at_mentions(prompt: &str, workspace_root: &Path) -> ExpandedPrompt {
    let tokens = extract_at_tokens(prompt);
    if tokens.is_empty() {
        return ExpandedPrompt {
            final_prompt: prompt.to_owned(),
            media_blocks: Vec::new(),
            attachments: Vec::new(),
            warnings: Vec::new(),
        };
    }

    let Ok(guard) = WorkspacePathGuard::new(workspace_root) else {
        return ExpandedPrompt {
            final_prompt: prompt.to_owned(),
            media_blocks: Vec::new(),
            attachments: Vec::new(),
            warnings: vec![format!(
                "unable to canonicalize workspace '{}'",
                workspace_root.display()
            )],
        };
    };

    let mut seen: Vec<(PathBuf, Option<LineRange>)> = Vec::new();
    let mut acc = MentionAccum::new();

    for raw_token in tokens {
        let Some((candidate_rel, line_range)) =
            resolve_existing_candidate(&guard, workspace_root, &raw_token, &mut acc.warnings)
        else {
            continue;
        };
        let seen_key = (candidate_rel.clone(), line_range);
        if seen.contains(&seen_key) {
            continue;
        }
        seen.push(seen_key);

        let display_path = candidate_rel
            .strip_prefix(guard.canonical_root())
            .unwrap_or(&candidate_rel)
            .display()
            .to_string();
        acc.attach_resolved(&candidate_rel, &display_path, &raw_token, line_range);
    }

    let final_prompt = if acc.appendix.is_empty() {
        prompt.to_owned()
    } else {
        format!(
            "{}\n\n<attached_workspace_context>\n{}</attached_workspace_context>",
            prompt.trim_end(),
            acc.appendix
        )
    };

    ExpandedPrompt {
        final_prompt,
        media_blocks: acc.media_blocks,
        attachments: acc.attachments,
        warnings: acc.warnings,
    }
}

const fn is_cjk_token_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '、'
    )
}

const fn is_at_leading_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(ch, '(' | '[' | '{' | '"' | '\'' | '`')
        || is_cjk_token_delimiter(ch)
        || is_cjk_ideograph(ch)
}

const fn is_cjk_ideograph(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

/// 抽取提示词中所有合法前导空白边界上的 `@path` 引用（跳过邮箱中的 `@`）。
pub fn extract_at_tokens(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = prompt.char_indices().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let (_, ch) = chars[i];
        if ch != '@' {
            i += 1;
            continue;
        }

        let preceded_by_boundary = i == 0 || is_at_leading_boundary(chars[i - 1].1);
        if !preceded_by_boundary {
            i += 1;
            continue;
        }

        if i + 1 >= chars.len() {
            break;
        }

        if chars[i + 1].1 == '"' {
            let start = i + 2;
            let mut end = start;
            while end < chars.len() && chars[end].1 != '"' {
                end += 1;
            }
            if end < chars.len() && end > start {
                let token: String = chars[start..end].iter().map(|(_, c)| *c).collect();
                if !token.trim().is_empty() {
                    out.push(token);
                }
                i = end + 1;
                continue;
            }
        }

        let start = i + 1;
        let mut end = start;
        while end < chars.len()
            && !chars[end].1.is_whitespace()
            && chars[end].1 != '`'
            && !is_cjk_token_delimiter(chars[end].1)
        {
            end += 1;
        }
        if end > start {
            let token: String = chars[start..end].iter().map(|(_, c)| *c).collect();
            if !token.is_empty() {
                out.push(token);
            }
        }
        i = end;
    }

    out
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> (String, bool) {
    let (prefix, cut) = medal_protocol::truncate_utf8_prefix(text, max_bytes);
    (prefix.to_owned(), cut)
}
