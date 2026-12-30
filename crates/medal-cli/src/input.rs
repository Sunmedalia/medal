//! 终端用户输入解析、`@path` 工作区文件引用展开与 `!cmd` 本地 Shell 快捷执行。
//!
//! # 安全边界
//! - 所有 `@file` / `@dir` 候选路径必须经过 [`medal_sandbox::WorkspacePathGuard`] 校验，
//!   彻底阻断 `../` 越界与软链接逃逸读取；
//! - 严格区分行首/空白后的 `@path` 与普通邮箱 `user@example.com` 或 Rust 属性；
//! - 限制单文件 64 KiB、单次展开总量 256 KiB 与目录最多 200 条目，跳过二进制文件。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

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

use crate::error::CliError;

const MAX_AT_FILE_BYTES: usize = 64 * 1024;
const MAX_AT_TOTAL_BYTES: usize = 256 * 1024;
const MAX_AT_DIR_ENTRIES: usize = 200;
const MAX_AT_MEDIA_BYTES: usize = 16 * 1024 * 1024;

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

    let mut seen: Vec<PathBuf> = Vec::new();
    let mut attachments = Vec::new();
    let mut media_blocks = Vec::new();
    let mut warnings = Vec::new();
    let mut appendix = String::new();
    let mut total_bytes = 0usize;
    let mut total_media_bytes = 0usize;

    for raw_token in tokens {
        let Some(candidate_rel) =
            resolve_existing_candidate(&guard, workspace_root, &raw_token, &mut warnings)
        else {
            continue;
        };
        if seen.contains(&candidate_rel) {
            continue;
        }
        seen.push(candidate_rel.clone());

        let display_path = candidate_rel
            .strip_prefix(guard.canonical_root())
            .unwrap_or(&candidate_rel)
            .display()
            .to_string();

        if candidate_rel.is_dir() {
            if total_bytes >= MAX_AT_TOTAL_BYTES {
                warnings.push(format!(
                    "skipped '@{raw_token}': attachment budget ({MAX_AT_TOTAL_BYTES} bytes) reached"
                ));
                continue;
            }
            append_directory_attachment(
                &candidate_rel,
                &display_path,
                &mut appendix,
                &mut attachments,
                &mut total_bytes,
            );
        } else if candidate_rel.is_file() {
            if try_append_multimodal_attachment(
                &candidate_rel,
                &display_path,
                &mut appendix,
                &mut media_blocks,
                &mut attachments,
                &mut warnings,
                &mut total_bytes,
                &mut total_media_bytes,
            ) {
                continue;
            }
            if total_bytes >= MAX_AT_TOTAL_BYTES {
                warnings.push(format!(
                    "skipped '@{raw_token}': attachment budget ({MAX_AT_TOTAL_BYTES} bytes) reached"
                ));
                continue;
            }
            append_file_attachment(
                &candidate_rel,
                &display_path,
                &mut appendix,
                &mut attachments,
                &mut warnings,
                &mut total_bytes,
            );
        }
    }

    let final_prompt = if appendix.is_empty() {
        prompt.to_owned()
    } else {
        format!(
            "{}\n\n<attached_workspace_context>\n{appendix}</attached_workspace_context>",
            prompt.trim_end()
        )
    };

    ExpandedPrompt {
        final_prompt,
        media_blocks,
        attachments,
        warnings,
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

fn resolve_existing_candidate(
    guard: &WorkspacePathGuard,
    workspace_root: &Path,
    raw_token: &str,
    warnings: &mut Vec<String>,
) -> Option<PathBuf> {
    let trimmed_punct = raw_token.trim_end_matches([',', ';', ')', ']', ':', '.']);
    let attempts: Vec<&str> = if trimmed_punct == raw_token || trimmed_punct.is_empty() {
        vec![raw_token]
    } else {
        vec![raw_token, trimmed_punct]
    };

    for attempt in attempts {
        let candidate = Path::new(attempt);
        match guard.validate(candidate, PathAccess::Read) {
            Ok(resolved) if resolved.exists() => return Some(resolved),
            Ok(_) => {}
            Err(err) => {
                // 当输入明确像是路径（含斜杠或以 `.` 开头）但被沙箱拦截时，给出明确安全提醒。
                let raw_joined = workspace_root.join(attempt);
                if attempt.contains('/') || attempt.starts_with('.') || raw_joined.exists() {
                    warnings.push(format!("blocked '@{attempt}': {err}"));
                    return None;
                }
            }
        }
    }
    None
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

        let preceded_by_boundary =
            i == 0 || chars[i - 1].1.is_whitespace() || matches!(chars[i - 1].1, '(' | '[' | '"');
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
        while end < chars.len() && !chars[end].1.is_whitespace() {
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

/// 在工作区中执行本地 `!command` 并捕获输出，用于 `/fullscreen` 模式下免切屏回显。
pub async fn run_local_shell_captured(
    command: &str,
    workspace_root: &Path,
) -> Result<(i32, String), CliError> {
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn()?;
    tokio::select! {
        out_res = child.wait_with_output() => {
            let output = out_res?;
            let code = output.status.code().unwrap_or(1);
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let err_txt = String::from_utf8_lossy(&output.stderr);
            if !err_txt.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err_txt);
            }
            if combined.len() > MAX_CAPTURED_SHELL_BYTES {
                let end = medal_protocol::floor_char_boundary(&combined, MAX_CAPTURED_SHELL_BYTES);
                combined.truncate(end);
                combined.push_str("\n… [output truncated]");
            }
            Ok((code, combined))
        }
        ctrl = tokio::signal::ctrl_c() => {
            let _ = ctrl;
            Err(CliError::Interrupted)
        }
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
}
