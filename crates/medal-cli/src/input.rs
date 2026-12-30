//! 终端用户输入解析、`@path` 工作区文件引用展开与 `!cmd` 本地 Shell 快捷执行。
//!
//! # 安全边界
//! - 所有 `@file` / `@dir` 候选路径必须经过 [`medal_sandbox::WorkspacePathGuard`] 校验，
//!   彻底阻断 `../` 越界与软链接逃逸读取；
//! - 严格区分行首/空白后的 `@path` 与普通邮箱 `user@example.com` 或 Rust 属性；
//! - 限制单文件 64 KiB、单次展开总量 256 KiB 与目录最多 200 条目，跳过二进制文件。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ignore::WalkBuilder;
use medal_core::{CommandSpec, ExecutionSandbox, PathAccess, SandboxError};
use medal_protocol::ContentBlock;
use medal_sandbox::{NoopSandbox, SandboxEnvPolicy, WorkspacePathGuard};
use medal_tools::multimodal::{
    MAX_IMAGE_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime, extract_pdf_summary,
    parse_image_dimensions, parse_ipynb_notebook,
};
use tokio_util::sync::CancellationToken;

use crate::error::CliError;

const MAX_AT_FILE_BYTES: usize = 64 * 1024;
const MAX_AT_TOTAL_BYTES: usize = 256 * 1024;
const MAX_AT_DIR_ENTRIES: usize = 200;
const MAX_AT_MEDIA_BYTES: usize = 16 * 1024 * 1024;
const MAX_AT_RANGE_SCAN_BYTES: usize = 16 * 1024 * 1024;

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

#[allow(clippy::too_many_arguments)]
fn try_append_multimodal_attachment(
    resolved: &Path,
    display_path: &str,
    appendix: &mut String,
    media_blocks: &mut Vec<ContentBlock>,
    attachments: &mut Vec<AttachedItem>,
    warnings: &mut Vec<String>,
    total_bytes: &mut usize,
    total_media_bytes: &mut usize,
) -> bool {
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => {
            append_image_attachment(
                resolved,
                display_path,
                appendix,
                media_blocks,
                attachments,
                warnings,
                total_media_bytes,
            );
            true
        }
        Some("pdf") => {
            append_pdf_attachment(
                resolved,
                display_path,
                appendix,
                media_blocks,
                attachments,
                warnings,
                total_media_bytes,
            );
            true
        }
        Some("ipynb") => {
            append_ipynb_attachment(
                resolved,
                display_path,
                appendix,
                media_blocks,
                attachments,
                warnings,
                total_bytes,
                total_media_bytes,
            );
            true
        }
        _ => false,
    }
}

fn append_image_attachment(
    resolved: &Path,
    display_path: &str,
    appendix: &mut String,
    media_blocks: &mut Vec<ContentBlock>,
    attachments: &mut Vec<AttachedItem>,
    warnings: &mut Vec<String>,
    total_media_bytes: &mut usize,
) {
    let Ok(meta) = std::fs::metadata(resolved) else {
        warnings.push(format!("failed to stat image '@{display_path}'"));
        return;
    };
    let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if len > MAX_IMAGE_BYTES || total_media_bytes.saturating_add(len) > MAX_AT_MEDIA_BYTES {
        warnings.push(format!(
            "skipped '@{display_path}': image size exceeds multimodal attachment budget"
        ));
        return;
    }
    let Ok(bytes) = std::fs::read(resolved) else {
        warnings.push(format!("failed to read image '@{display_path}'"));
        return;
    };
    let Some(mime) = detect_image_mime(&bytes) else {
        warnings.push(format!(
            "skipped '@{display_path}': file does not match PNG/JPEG/GIF/WebP signature"
        ));
        return;
    };
    let dims = parse_image_dimensions(mime, &bytes)
        .map(|(w, h)| format!(" {w}x{h}"))
        .unwrap_or_default();
    *total_media_bytes = total_media_bytes.saturating_add(bytes.len());
    media_blocks.push(ContentBlock::image_base64(mime, BASE64.encode(&bytes)));
    let _ = writeln!(
        appendix,
        "<image path=\"{display_path}\" media_type=\"{mime}\"{dims} bytes=\"{}\" />",
        bytes.len()
    );
    attachments.push(AttachedItem {
        display_path: display_path.to_owned(),
        is_dir: false,
        bytes: bytes.len(),
        truncated: false,
    });
}

fn append_pdf_attachment(
    resolved: &Path,
    display_path: &str,
    appendix: &mut String,
    media_blocks: &mut Vec<ContentBlock>,
    attachments: &mut Vec<AttachedItem>,
    warnings: &mut Vec<String>,
    total_media_bytes: &mut usize,
) {
    let Ok(meta) = std::fs::metadata(resolved) else {
        warnings.push(format!("failed to stat PDF '@{display_path}'"));
        return;
    };
    let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if len > MAX_PDF_INLINE_BYTES || total_media_bytes.saturating_add(len) > MAX_AT_MEDIA_BYTES {
        warnings.push(format!(
            "skipped '@{display_path}': PDF size exceeds multimodal attachment budget"
        ));
        return;
    }
    let Ok(bytes) = std::fs::read(resolved) else {
        warnings.push(format!("failed to read PDF '@{display_path}'"));
        return;
    };
    if !bytes.starts_with(b"%PDF-") {
        warnings.push(format!("skipped '@{display_path}': invalid PDF header"));
        return;
    }
    let (header, extracted) = extract_pdf_summary(&bytes);
    *total_media_bytes = total_media_bytes.saturating_add(bytes.len());
    media_blocks.push(ContentBlock::document_base64(
        "application/pdf",
        BASE64.encode(&bytes),
        Some(display_path.to_owned()),
        (!extracted.is_empty()).then_some(extracted),
    ));
    let _ = writeln!(
        appendix,
        "<document path=\"{display_path}\" media_type=\"application/pdf\" info=\"{header}\" />"
    );
    attachments.push(AttachedItem {
        display_path: display_path.to_owned(),
        is_dir: false,
        bytes: bytes.len(),
        truncated: false,
    });
}

#[allow(clippy::too_many_arguments)]
fn append_ipynb_attachment(
    resolved: &Path,
    display_path: &str,
    appendix: &mut String,
    media_blocks: &mut Vec<ContentBlock>,
    attachments: &mut Vec<AttachedItem>,
    warnings: &mut Vec<String>,
    total_bytes: &mut usize,
    total_media_bytes: &mut usize,
) {
    let Ok(raw) = std::fs::read_to_string(resolved) else {
        warnings.push(format!("failed to read notebook '@{display_path}'"));
        return;
    };
    let Ok((rendered, images)) = parse_ipynb_notebook(&raw, display_path) else {
        warnings.push(format!("failed to parse notebook '@{display_path}'"));
        return;
    };
    let remaining = MAX_AT_TOTAL_BYTES.saturating_sub(*total_bytes);
    let cap = MAX_AT_FILE_BYTES.min(remaining);
    let (bounded, truncated) = medal_protocol::truncate_utf8_prefix(&rendered, cap);
    *total_bytes = total_bytes.saturating_add(bounded.len());
    let _ = writeln!(appendix, "<notebook path=\"{display_path}\">");
    appendix.push_str(bounded);
    if !bounded.ends_with('\n') {
        appendix.push('\n');
    }
    appendix.push_str("</notebook>\n");
    for (mime, b64, _) in images {
        let approx = (b64.len() / 4).saturating_mul(3);
        if total_media_bytes.saturating_add(approx) <= MAX_AT_MEDIA_BYTES {
            *total_media_bytes = total_media_bytes.saturating_add(approx);
            media_blocks.push(ContentBlock::image_base64(mime, b64));
        }
    }
    attachments.push(AttachedItem {
        display_path: display_path.to_owned(),
        is_dir: false,
        bytes: bounded.len(),
        truncated,
    });
}

const TRAILING_TOKEN_PUNCT: [char; 28] = [
    ',', ';', ')', ']', '}', ':', '.', '!', '?', '`', '\'', '"', '，', '。', '！', '？', '；',
    '：', '（', '）', '【', '】', '《', '》', '“', '”', '‘', '’',
];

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

fn trim_token_edges(raw: &str) -> &str {
    raw.trim_matches(|c: char| c == '`' || c == '、' || TRAILING_TOKEN_PUNCT.contains(&c))
}

enum RangeParseResult<'a> {
    Valid(&'a str, LineRange),
    Invalid(&'a str),
    None,
}

fn split_path_and_line_range(token: &str) -> RangeParseResult<'_> {
    let Some((prefix, suffix)) = token.rsplit_once(':') else {
        return RangeParseResult::None;
    };
    if prefix.is_empty() || suffix.is_empty() {
        return RangeParseResult::None;
    }
    if let Some((start_raw, end_raw)) = suffix.split_once('-') {
        if !start_raw.is_empty()
            && !end_raw.is_empty()
            && start_raw.bytes().all(|b| b.is_ascii_digit())
            && end_raw.bytes().all(|b| b.is_ascii_digit())
        {
            if let (Ok(start), Ok(end)) = (start_raw.parse::<usize>(), end_raw.parse::<usize>())
                && start >= 1
                && end >= start
            {
                return RangeParseResult::Valid(prefix, LineRange { start, end });
            }
            return RangeParseResult::Invalid(prefix);
        }
        return RangeParseResult::None;
    }
    if suffix.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(line) = suffix.parse::<usize>()
            && line >= 1
        {
            return RangeParseResult::Valid(
                prefix,
                LineRange {
                    start: line,
                    end: line,
                },
            );
        }
        return RangeParseResult::Invalid(prefix);
    }
    RangeParseResult::None
}

fn resolve_existing_candidate(
    guard: &WorkspacePathGuard,
    workspace_root: &Path,
    raw_token: &str,
    warnings: &mut Vec<String>,
) -> Option<(PathBuf, Option<LineRange>)> {
    let trimmed =
        raw_token.trim_end_matches(|c: char| c == '、' || TRAILING_TOKEN_PUNCT.contains(&c));
    let edge_trimmed = trim_token_edges(raw_token);
    let mut attempts: Vec<&str> = Vec::with_capacity(3);
    attempts.push(raw_token);
    if !trimmed.is_empty() && !attempts.contains(&trimmed) {
        attempts.push(trimmed);
    }
    if !edge_trimmed.is_empty() && !attempts.contains(&edge_trimmed) {
        attempts.push(edge_trimmed);
    }

    for attempt in &attempts {
        if let Some(found) = try_validate_candidate(guard, workspace_root, attempt, warnings) {
            return Some((found, None));
        }
    }

    for attempt in &attempts {
        match split_path_and_line_range(attempt) {
            RangeParseResult::Valid(path_part, range) => {
                if let Some(found) =
                    try_validate_candidate(guard, workspace_root, path_part, warnings)
                {
                    return Some((found, Some(range)));
                }
            }
            RangeParseResult::Invalid(path_part) => {
                if try_validate_candidate(guard, workspace_root, path_part, warnings).is_some() {
                    warnings.push(format!(
                        "invalid line range in '@{attempt}' (expected 1-based :line or :start-end with start <= end)"
                    ));
                    return None;
                }
            }
            RangeParseResult::None => {}
        }
    }
    None
}

fn try_validate_candidate(
    guard: &WorkspacePathGuard,
    workspace_root: &Path,
    attempt: &str,
    warnings: &mut Vec<String>,
) -> Option<PathBuf> {
    let candidate = Path::new(attempt);
    match guard.validate(candidate, PathAccess::Read) {
        Ok(resolved) if resolved.exists() => Some(resolved),
        Ok(_) => None,
        Err(err) => {
            // 当输入明确像是路径（含斜杠或以 `.` 开头）但被沙箱拦截时，给出明确安全提醒。
            let raw_joined = workspace_root.join(attempt);
            if attempt.contains('/') || attempt.starts_with('.') || raw_joined.exists() {
                let msg = format!("blocked '@{attempt}': {err}");
                if !warnings.contains(&msg) {
                    warnings.push(msg);
                }
            }
            None
        }
    }
}

#[allow(clippy::too_many_lines)]
fn append_file_range_attachment(
    resolved: &Path,
    display_path: &str,
    range: LineRange,
    appendix: &mut String,
    attachments: &mut Vec<AttachedItem>,
    warnings: &mut Vec<String>,
    total_bytes: &mut usize,
) {
    let remaining = MAX_AT_TOTAL_BYTES.saturating_sub(*total_bytes);
    let cap = MAX_AT_FILE_BYTES.min(remaining);
    let Ok(file) = std::fs::File::open(resolved) else {
        warnings.push(format!(
            "skipped unreadable file '@{display_path}:{}'",
            range.format_suffix()
        ));
        return;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        warnings.push(format!("skipped non-regular file '@{display_path}'"));
        return;
    }

    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    let mut line_no = 0usize;
    let mut scanned_bytes = 0usize;
    let mut body = String::new();
    let mut truncated = false;
    let mut actual_end = 0usize;

    loop {
        line_buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line_buf) else {
            warnings.push(format!(
                "skipped unreadable file '@{display_path}:{}'",
                range.format_suffix()
            ));
            return;
        };
        if n == 0 {
            break;
        }
        scanned_bytes = scanned_bytes.saturating_add(n);
        if line_buf.contains(&0) {
            warnings.push(format!(
                "skipped binary, non-UTF-8 or unreadable file '@{display_path}'"
            ));
            return;
        }
        line_no += 1;
        if line_no >= range.start && line_no <= range.end {
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                warnings.push(format!(
                    "skipped binary, non-UTF-8 or unreadable file '@{display_path}'"
                ));
                return;
            };
            let stripped = text.trim_end_matches(['\r', '\n']);
            let formatted = format!("{line_no:>4} | {stripped}\n");
            if body.len().saturating_add(formatted.len()) > cap {
                let avail = cap.saturating_sub(body.len());
                if avail > 0 {
                    let (part, _) = truncate_utf8_prefix(&formatted, avail);
                    body.push_str(&part);
                    if !body.ends_with('\n') {
                        body.push('\n');
                    }
                    actual_end = line_no;
                }
                truncated = true;
                break;
            }
            body.push_str(&formatted);
            actual_end = line_no;
        }
        if line_no >= range.end {
            break;
        }
        if scanned_bytes >= MAX_AT_RANGE_SCAN_BYTES {
            warnings.push(format!(
                "line range {} exceeds scan limit ({MAX_AT_RANGE_SCAN_BYTES} bytes) for '@{display_path}'",
                range.format_suffix()
            ));
            return;
        }
    }

    if actual_end == 0 {
        warnings.push(format!(
            "line range {} out of bounds for '@{display_path}' (file has {line_no} line(s))",
            range.format_suffix()
        ));
        return;
    }

    let effective_range = LineRange {
        start: range.start,
        end: actual_end,
    };
    let range_label = effective_range.format_suffix();
    let kept = body.len();
    *total_bytes = total_bytes.saturating_add(kept);

    let _ = writeln!(
        appendix,
        "<file path=\"{display_path}\" lines=\"{range_label}\">"
    );
    appendix.push_str(&body);
    if truncated {
        let _ = writeln!(appendix, "... [truncated: attached {kept} bytes]");
    }
    appendix.push_str("</file>\n");

    attachments.push(AttachedItem {
        display_path: format!("{display_path}:{range_label}"),
        is_dir: false,
        bytes: kept,
        truncated,
    });
}

fn append_file_attachment(
    resolved: &Path,
    display_path: &str,
    appendix: &mut String,
    attachments: &mut Vec<AttachedItem>,
    warnings: &mut Vec<String>,
    total_bytes: &mut usize,
) {
    let remaining = MAX_AT_TOTAL_BYTES.saturating_sub(*total_bytes);
    let cap = MAX_AT_FILE_BYTES.min(remaining);
    let Ok((bounded, truncated)) = read_text_prefix(resolved, cap) else {
        warnings.push(format!(
            "skipped binary, non-UTF-8 or unreadable file '@{display_path}'"
        ));
        return;
    };
    let kept = bounded.len();
    *total_bytes = total_bytes.saturating_add(kept);

    let _ = writeln!(appendix, "<file path=\"{display_path}\">");
    appendix.push_str(&bounded);
    if !bounded.ends_with('\n') {
        appendix.push('\n');
    }
    if truncated {
        let _ = writeln!(appendix, "... [truncated: attached {kept} bytes]");
    }
    appendix.push_str("</file>\n");

    attachments.push(AttachedItem {
        display_path: display_path.to_owned(),
        is_dir: false,
        bytes: kept,
        truncated,
    });
}

fn append_directory_attachment(
    resolved: &Path,
    display_path: &str,
    appendix: &mut String,
    attachments: &mut Vec<AttachedItem>,
    total_bytes: &mut usize,
) {
    let mut entries = Vec::new();
    let mut truncated = false;
    let walker = WalkBuilder::new(resolved)
        .max_depth(Some(4))
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();

    for item in walker.flatten() {
        let path = item.path();
        if path == resolved {
            continue;
        }
        if entries.len() >= MAX_AT_DIR_ENTRIES {
            truncated = true;
            break;
        }
        if let Ok(rel) = path.strip_prefix(resolved) {
            let mut label = rel.display().to_string();
            if path.is_dir() {
                label.push('/');
            }
            entries.push(label);
        }
    }
    entries.sort();

    let mut body = entries.join("\n");
    if truncated {
        let _ = write!(
            body,
            "\n... [directory listing capped at {MAX_AT_DIR_ENTRIES} entries]"
        );
    }
    let (body, clipped) =
        truncate_utf8_prefix(&body, MAX_AT_TOTAL_BYTES.saturating_sub(*total_bytes));
    truncated |= clipped;
    let kept = body.len();
    *total_bytes = total_bytes.saturating_add(kept);

    let _ = writeln!(appendix, "<directory path=\"{display_path}\">");
    appendix.push_str(&body);
    appendix.push_str("\n</directory>\n");

    attachments.push(AttachedItem {
        display_path: display_path.to_owned(),
        is_dir: true,
        bytes: kept,
        truncated,
    });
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

// 读取时就限制内存，额外一个字节用于区分恰好达到上限与需要截断。
pub(crate) fn read_text_prefix(path: &Path, cap: usize) -> std::io::Result<(String, bool)> {
    use std::io::{Error, ErrorKind, Read};
    let mut bytes = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    std::fs::File::open(path)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > cap;
    bytes.truncate(cap);
    if bytes.contains(&0) {
        return Err(Error::new(ErrorKind::InvalidData, "binary file"));
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()])
                .map_err(|err| Error::new(ErrorKind::InvalidData, err))?
        }
        Err(e) => return Err(Error::new(ErrorKind::InvalidData, e)),
    };
    Ok((text.to_owned(), truncated))
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> (String, bool) {
    let (prefix, cut) = medal_protocol::truncate_utf8_prefix(text, max_bytes);
    (prefix.to_owned(), cut)
}

const MAX_CAPTURED_SHELL_BYTES: usize = 64 * 1024;

/// 在工作区中直接执行本地 `!command` Shell 逃逸命令，不进入智能体上下文且零 Token 消耗。
pub async fn run_local_shell(command: &str, workspace_root: &Path) -> Result<i32, CliError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse(
            "usage: !<shell command> (for example !git status)".to_owned(),
        ));
    }

    #[cfg(unix)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(trimmed);
        c
    };
    #[cfg(not(unix))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(trimmed);
        c
    };

    cmd.current_dir(workspace_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    tokio::select! {
        status_res = child.wait() => {
            let status = status_res?;
            Ok(status.code().unwrap_or(1))
        }
        ctrl = tokio::signal::ctrl_c() => {
            let _ = ctrl;
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(CliError::Interrupted)
        }
    }
}

/// 在工作区中执行本地 `!command` 并有界捕获输出，用于 `/fullscreen` 模式下免切屏回显。
///
/// 底层通过 [`NoopSandbox`] 复用 `medal-sandbox` 的有界流式管道采集与独立进程组（`process_group(0)` +
/// `rustix` `-PGID` 信号回收），防止 `!cat hugefile` OOM 及取消时残留孙进程挂起。
pub async fn run_local_shell_captured(
    command: &str,
    workspace_root: &Path,
) -> Result<(i32, String), CliError> {
    let cancel = CancellationToken::new();
    let cancel_on_ctrl_c = cancel.clone();
    let exec_fut = run_local_shell_captured_with_cancel(command, workspace_root, cancel);
    tokio::pin!(exec_fut);

    tokio::select! {
        res = &mut exec_fut => res,
        ctrl = tokio::signal::ctrl_c() => {
            let _ = ctrl;
            cancel_on_ctrl_c.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(500), exec_fut).await;
            Err(CliError::Interrupted)
        }
    }
}

/// 同 [`run_local_shell_captured`]，支持显式注入 [`CancellationToken`] 以协作式终止整个进程组。
pub async fn run_local_shell_captured_with_cancel(
    command: &str,
    workspace_root: &Path,
    cancel: CancellationToken,
) -> Result<(i32, String), CliError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse(
            "usage: !<shell command> (for example !git status)".to_owned(),
        ));
    }

    let sandbox = NoopSandbox::new(workspace_root)?.with_env_policy(SandboxEnvPolicy {
        scrub_secrets: false,
        pass_through: Vec::new(),
        extra_scrub: Vec::new(),
    });

    #[cfg(unix)]
    let (program, args) = ("sh".to_owned(), vec!["-c".to_owned(), trimmed.to_owned()]);
    #[cfg(not(unix))]
    let (program, args) = ("cmd".to_owned(), vec!["/C".to_owned(), trimmed.to_owned()]);

    let spec = CommandSpec {
        program,
        args,
        cwd: PathBuf::from("."),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(60 * 60 * 24),
        allow_network: true,
    };

    match sandbox.exec(spec, cancel).await {
        Ok(output) => {
            let code = output.exit_code.unwrap_or(1);
            let mut combined = output.stdout;
            if !output.stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&output.stderr);
            }
            if combined.len() > MAX_CAPTURED_SHELL_BYTES {
                let end = medal_protocol::floor_char_boundary(&combined, MAX_CAPTURED_SHELL_BYTES);
                combined.truncate(end);
                combined.push_str("\n… [output truncated]");
            }
            Ok((code, combined))
        }
        Err(SandboxError::Cancelled) => Err(CliError::Interrupted),
        Err(err) => Err(CliError::Sandbox(err)),
    }
}

#[cfg(test)]
mod tests {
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
        let prompt =
            "请帮我看看@src/lib.rs，还有（`@src/main.rs`）！邮箱 test@example.com 不应误伤。";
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
}
