//! `@path` 工作区文件/目录引用展开与多模态（图片 / PDF / Notebook）附件加载。
//!
//! # 安全边界
//! - 所有 `@file` / `@dir` 候选路径必须经过 [`medal_sandbox::WorkspacePathGuard`] 校验，
//!   彻底阻断 `../` 越界与软链接逃逸读取；
//! - 严格区分行首/空白后的 `@path` 与普通邮箱 `user@example.com` 或 Rust 属性；
//! - 限制单文件 64 KiB、单次展开总量 256 KiB 与目录最多 200 条目，跳过二进制文件。

use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ignore::WalkBuilder;
use medal_app::memory::read_text_prefix;
use medal_core::PathAccess;
use medal_protocol::ContentBlock;
use medal_sandbox::WorkspacePathGuard;
use medal_tools::multimodal::parse_ipynb_notebook;
pub use medal_tools::multimodal::{
    MAX_IMAGE_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime, extract_pdf_summary,
    is_multimodal_path, parse_image_dimensions,
};

const MAX_AT_TOTAL_BYTES: usize = 256 * 1024;
const MAX_AT_FILE_BYTES: usize = 64 * 1024;
const MAX_AT_DIR_ENTRIES: usize = 200;
const MAX_AT_MEDIA_BYTES: usize = 16 * 1024 * 1024;
const MAX_AT_RANGE_SCAN_BYTES: usize = 16 * 1024 * 1024;

const TRAILING_TOKEN_PUNCT: [char; 28] = [
    ',', ';', ')', ']', '}', ':', '.', '!', '?', '`', '\'', '"', '，', '。', '！', '？', '；',
    '：', '（', '）', '【', '】', '《', '》', '“', '”', '‘', '’',
];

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

/// 经 `@path` 展开后的单个附件摘要（供客户端提示用户已附带的文件/目录）。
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
