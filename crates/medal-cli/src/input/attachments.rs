use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ignore::WalkBuilder;
use medal_core::PathAccess;
use medal_protocol::ContentBlock;
use medal_sandbox::WorkspacePathGuard;
use medal_tools::multimodal::{
    MAX_IMAGE_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime, extract_pdf_summary,
    parse_image_dimensions, parse_ipynb_notebook,
};

use super::{AttachedItem, LineRange, MAX_AT_TOTAL_BYTES, read_text_prefix, truncate_utf8_prefix};

const MAX_AT_FILE_BYTES: usize = 64 * 1024;
const MAX_AT_DIR_ENTRIES: usize = 200;
const MAX_AT_MEDIA_BYTES: usize = 16 * 1024 * 1024;
const MAX_AT_RANGE_SCAN_BYTES: usize = 16 * 1024 * 1024;

const TRAILING_TOKEN_PUNCT: [char; 28] = [
    ',', ';', ')', ']', '}', ':', '.', '!', '?', '`', '\'', '"', '，', '。', '！', '？', '；',
    '：', '（', '）', '【', '】', '《', '》', '“', '”', '‘', '’',
];

#[allow(clippy::too_many_arguments)]
pub(super) fn try_append_multimodal_attachment(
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

pub(super) fn resolve_existing_candidate(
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
pub(super) fn append_file_range_attachment(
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

pub(super) fn append_file_attachment(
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

pub(super) fn append_directory_attachment(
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
