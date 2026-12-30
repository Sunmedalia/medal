//! 多模态文件结构化读取：支持图片（PNG/JPEG/GIF/WebP）、PDF 文档与 Jupyter Notebook（`.ipynb`）。

use std::fmt::Write as _;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use medal_core::{ToolError, ToolOutput};
use medal_protocol::{MediaSource, ToolOutputBlock};
use serde_json::Value;
use tokio::io::AsyncReadExt as _;

/// 单张图片允许读取的最大字节数（10 MiB）。
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// 单个 PDF 允许读取的最大字节数（12 MiB）。
pub const MAX_PDF_BYTES: usize = 12 * 1024 * 1024;
/// 单个 PDF 允许内联 Base64 透传给模型的最大字节数（8 MiB）。
pub const MAX_PDF_INLINE_BYTES: usize = 8 * 1024 * 1024;
/// 单个 `.ipynb` 文件允许读取的最大字节数（16 MiB）。
pub const MAX_IPYNB_BYTES: usize = 16 * 1024 * 1024;
/// 单个 Notebook 最多提取的嵌入图片输出块数，防止上下文爆炸。
const MAX_IPYNB_IMAGES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MultimodalKind {
    Image,
    Pdf,
    Ipynb,
}

pub(crate) fn classify_multimodal_path(path: &Path) -> Option<MultimodalKind> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("ipynb") => Some(MultimodalKind::Ipynb),
        Some("pdf") => Some(MultimodalKind::Pdf),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => Some(MultimodalKind::Image),
        _ => None,
    }
}

/// 判断路径扩展名是否属于受支持的多模态格式（图片 / PDF / `.ipynb`）。
pub fn is_multimodal_path(path: &Path) -> bool {
    classify_multimodal_path(path).is_some()
}

/// 直接从已通过沙箱 FD 打开的 [`tokio::fs::File`] 按已识别多模态类型读取并解析，
/// 消除二次按路径打开带来的 TOCTOU 竞争窗口，并返回原始字节供调用方记录 SHA-256 快照。
pub(crate) async fn read_multimodal_from_file(
    kind: MultimodalKind,
    file: tokio::fs::File,
    display_path: &str,
    file_len: u64,
) -> Result<(ToolOutput, Vec<u8>), ToolError> {
    let (max_bytes, label) = match kind {
        MultimodalKind::Image => (MAX_IMAGE_BYTES, "image"),
        MultimodalKind::Pdf => (MAX_PDF_BYTES, "PDF"),
        MultimodalKind::Ipynb => (MAX_IPYNB_BYTES, "notebook"),
    };
    if usize::try_from(file_len).unwrap_or(usize::MAX) > max_bytes {
        return Err(ToolError::ExecutionFailed {
            message: format!(
                "{label} '{display_path}' is {file_len} bytes, exceeding the {max_bytes}-byte limit"
            ),
        });
    }

    let cap = usize::try_from(file_len).unwrap_or(0).min(1024 * 1024);
    let mut bytes = Vec::with_capacity(cap);
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read {label} '{display_path}': {err}"),
        })?;
    if bytes.len() > max_bytes {
        return Err(ToolError::ExecutionFailed {
            message: format!(
                "{label} '{display_path}' exceeded the {max_bytes}-byte limit while reading"
            ),
        });
    }

    let output = match kind {
        MultimodalKind::Image => decode_image_bytes(&bytes, display_path)?,
        MultimodalKind::Pdf => decode_pdf_bytes(&bytes, display_path)?,
        MultimodalKind::Ipynb => decode_ipynb_bytes(&bytes, display_path)?,
    };
    Ok((output, bytes))
}

/// 检测文件是否为受支持的多模态格式并按对应格式读取；普通文本文件返回 `Ok(None)`。
pub async fn try_read_multimodal_file(
    safe_path: &Path,
    display_path: &str,
    file_len: u64,
) -> Result<Option<ToolOutput>, ToolError> {
    let Some(kind) = classify_multimodal_path(safe_path) else {
        return Ok(None);
    };
    let file =
        tokio::fs::File::open(safe_path)
            .await
            .map_err(|err| ToolError::ExecutionFailed {
                message: format!("failed to read '{display_path}': {err}"),
            })?;
    let (out, _) = read_multimodal_from_file(kind, file, display_path, file_len).await?;
    Ok(Some(out))
}

/// 根据文件魔数识别图片 MIME 类型（防扩展名伪造）。
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// 解析常见图片格式的像素宽高（纯安全 Rust，零外部依赖）。
pub fn parse_image_dimensions(mime: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" if bytes.len() >= 24 => {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some((w, h))
        }
        "image/gif" if bytes.len() >= 10 => {
            let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
            let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
            Some((w, h))
        }
        "image/jpeg" => parse_jpeg_dimensions(bytes),
        "image/webp" => parse_webp_dimensions(bytes),
        _ => None,
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // 独立标记无长度段
        if matches!(marker, 0xD8 | 0xD9 | 0x01 | 0xD0..=0xD7) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        ) && seg_len >= 7
        {
            let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return Some((w, h));
        }
        i += seg_len;
    }
    None
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 {
        return None;
    }
    let chunk = &bytes[12..16];
    if chunk == b"VP8X" && bytes.len() >= 30 {
        let w =
            1 + (u32::from(bytes[24]) | (u32::from(bytes[25]) << 8) | (u32::from(bytes[26]) << 16));
        let h =
            1 + (u32::from(bytes[27]) | (u32::from(bytes[28]) << 8) | (u32::from(bytes[29]) << 16));
        return Some((w, h));
    }
    if chunk == b"VP8 " && bytes.len() >= 30 {
        let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
        let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
        return Some((w, h));
    }
    None
}

fn decode_image_bytes(bytes: &[u8], display_path: &str) -> Result<ToolOutput, ToolError> {
    let mime = detect_image_mime(bytes).ok_or_else(|| ToolError::ExecutionFailed {
        message: format!("'{display_path}' is not a valid PNG/JPEG/GIF/WebP image"),
    })?;
    let dims = parse_image_dimensions(mime, bytes)
        .map(|(w, h)| format!(", {w}x{h}"))
        .unwrap_or_default();
    let kb = bytes.len().div_ceil(1024);
    let summary = format!("{display_path} ({mime}{dims}, {kb} KiB)");
    let b64 = BASE64.encode(bytes);
    Ok(ToolOutput::blocks(vec![
        ToolOutputBlock::text(summary),
        ToolOutputBlock::image_base64(mime, b64, Some(display_path.to_owned())),
    ]))
}

/// 从 PDF 原始字节提取基础元信息与未压缩文本流摘要。
pub fn extract_pdf_summary(bytes: &[u8]) -> (String, String) {
    let text_lossy = String::from_utf8_lossy(bytes);
    let version = text_lossy
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("%PDF-"))
        .map_or("unknown", |v| v.trim());

    // 粗略估算页数：统计 `/Type /Page`（排除 `/Type /Pages`）
    let mut page_count = 0usize;
    let mut search = text_lossy.as_ref();
    while let Some(pos) = search.find("/Type") {
        let rest = search[pos + 5..].trim_start();
        if let Some(after) = rest.strip_prefix("/Page")
            && !after.starts_with('s')
        {
            page_count += 1;
        }
        search = &search[pos + 5..];
    }

    let title = extract_pdf_info_string(&text_lossy, "/Title");
    let author = extract_pdf_info_string(&text_lossy, "/Author");

    let mut header = format!(
        "PDF v{version}, ~{page_count} page(s), {} bytes",
        bytes.len()
    );
    if let Some(t) = title {
        let _ = write!(header, ", title=\"{t}\"");
    }
    if let Some(a) = author {
        let _ = write!(header, ", author=\"{a}\"");
    }

    let extracted = extract_pdf_literal_text(bytes, 16 * 1024);
    (header, extracted)
}

fn extract_pdf_info_string(raw: &str, key: &str) -> Option<String> {
    let pos = raw.find(key)?;
    let rest = raw[pos + key.len()..].trim_start();
    let after_open = rest.strip_prefix('(')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in after_open.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == ')' {
            break;
        }
        if out.len() >= 160 {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn extract_pdf_literal_text(bytes: &[u8], max_bytes: usize) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut cursor = s.as_ref();
    while let Some(bt) = cursor.find("BT") {
        let after_bt = &cursor[bt + 2..];
        let Some(et) = after_bt.find("ET") else {
            break;
        };
        let block = &after_bt[..et];
        let mut in_paren = false;
        let mut escaped = false;
        let mut depth = 0usize;
        let mut piece = String::new();
        for ch in block.chars() {
            if !in_paren {
                if ch == '(' {
                    in_paren = true;
                    depth = 1;
                    piece.clear();
                }
            } else if escaped {
                match ch {
                    'n' => piece.push('\n'),
                    'r' => piece.push('\r'),
                    't' => piece.push('\t'),
                    other => piece.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '(' {
                depth += 1;
                piece.push(ch);
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    in_paren = false;
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() && trimmed.chars().any(char::is_alphanumeric) {
                        if !out.is_empty() {
                            out.push(' ');
                        }
                        out.push_str(trimmed);
                        if out.len() >= max_bytes {
                            return out;
                        }
                    }
                } else {
                    piece.push(ch);
                }
            } else if !ch.is_control() || ch == '\n' || ch == '\t' {
                piece.push(ch);
            }
        }
        cursor = &after_bt[et + 2..];
    }
    out
}

fn decode_pdf_bytes(bytes: &[u8], display_path: &str) -> Result<ToolOutput, ToolError> {
    if !bytes.starts_with(b"%PDF-") {
        return Err(ToolError::ExecutionFailed {
            message: format!("'{display_path}' does not have a valid %PDF- header"),
        });
    }
    let (header, extracted) = extract_pdf_summary(bytes);
    let text_summary = if extracted.is_empty() {
        format!(
            "{display_path} ({header})\n[PDF text streams are compressed or image-only; native PDF payload attached when within size cap]"
        )
    } else {
        format!("{display_path} ({header})\n\n{extracted}")
    };

    let source = (bytes.len() <= MAX_PDF_INLINE_BYTES).then(|| MediaSource::Base64 {
        data: BASE64.encode(bytes),
    });

    Ok(ToolOutput::blocks(vec![
        ToolOutputBlock::text(text_summary),
        ToolOutputBlock::resource(
            display_path,
            "application/pdf",
            Some(display_path.to_owned()),
            (!extracted.is_empty()).then_some(extracted),
            source,
        ),
    ]))
}

/// Notebook 中提取出的单张嵌入图片 `(mime_type, base64_data, alt_text)`。
pub type NotebookImage = (String, String, String);

/// 将 Jupyter Notebook（`.ipynb`）JSON 解析为结构化文本与嵌入图片列表。
pub fn parse_ipynb_notebook(
    raw: &str,
    display_path: &str,
) -> Result<(String, Vec<NotebookImage>), ToolError> {
    let root: Value = serde_json::from_str(raw).map_err(|err| ToolError::ExecutionFailed {
        message: format!("failed to parse notebook '{display_path}': {err}"),
    })?;

    let nbformat = root["nbformat"].as_u64().unwrap_or(4);
    let kernel = root["metadata"]["kernelspec"]["display_name"]
        .as_str()
        .or_else(|| root["metadata"]["language_info"]["name"].as_str())
        .unwrap_or("unknown");
    let cells = root["cells"]
        .as_array()
        .ok_or_else(|| ToolError::ExecutionFailed {
            message: format!("notebook '{display_path}' is missing top-level 'cells' array"),
        })?;

    let mut out = format!(
        "{display_path} (Jupyter Notebook nbformat v{nbformat}, kernel: {kernel}, {} cells)\n",
        cells.len()
    );
    let mut images = Vec::new();

    for (idx, cell) in cells.iter().enumerate() {
        let cell_no = idx + 1;
        let cell_type = cell["cell_type"].as_str().unwrap_or("unknown");
        let exec_count = cell["execution_count"]
            .as_u64()
            .map(|n| format!(" [In {n}]"))
            .unwrap_or_default();
        let source = join_json_string_lines(&cell["source"]);

        let _ = writeln!(out, "\n--- Cell {cell_no} ({cell_type}){exec_count} ---");
        if !source.is_empty() {
            out.push_str(&source);
            if !source.ends_with('\n') {
                out.push('\n');
            }
        }

        if let Some(outputs) = cell["outputs"].as_array() {
            for output in outputs {
                render_ipynb_output(output, cell_no, &mut out, &mut images);
            }
        }
    }

    Ok((out.trim_end().to_owned(), images))
}

fn render_ipynb_output(
    output: &Value,
    cell_no: usize,
    out: &mut String,
    images: &mut Vec<(String, String, String)>,
) {
    let output_type = output["output_type"].as_str().unwrap_or("");
    match output_type {
        "stream" => {
            let name = output["name"].as_str().unwrap_or("stdout");
            let text = join_json_string_lines(&output["text"]);
            if !text.trim().is_empty() {
                let _ = writeln!(out, "[{name}] {}", text.trim_end());
            }
        }
        "error" => {
            let ename = output["ename"].as_str().unwrap_or("Error");
            let evalue = output["evalue"].as_str().unwrap_or("");
            let _ = writeln!(out, "[error] {ename}: {evalue}");
        }
        "execute_result" | "display_data" => {
            let data = &output["data"];
            let plain = join_json_string_lines(&data["text/plain"]);
            if !plain.trim().is_empty() {
                let _ = writeln!(out, "[output] {}", plain.trim_end());
            }
            for mime in ["image/png", "image/jpeg"] {
                if images.len() >= MAX_IPYNB_IMAGES {
                    break;
                }
                let raw_b64 = join_json_string_lines(&data[mime]);
                let cleaned: String = raw_b64.chars().filter(|c| !c.is_whitespace()).collect();
                if !cleaned.is_empty() {
                    let alt = format!("cell {cell_no} output ({mime})");
                    let _ = writeln!(out, "[embedded image: {alt}]");
                    images.push((mime.to_owned(), cleaned, alt));
                }
            }
        }
        _ => {}
    }
}

fn join_json_string_lines(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut buf = String::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    buf.push_str(s);
                }
            }
            buf
        }
        _ => String::new(),
    }
}

fn decode_ipynb_bytes(bytes: &[u8], display_path: &str) -> Result<ToolOutput, ToolError> {
    let raw = std::str::from_utf8(bytes).map_err(|err| ToolError::ExecutionFailed {
        message: format!("failed to read notebook '{display_path}' as UTF-8: {err}"),
    })?;
    let (rendered, images) = parse_ipynb_notebook(raw, display_path)?;
    let mut blocks = vec![ToolOutputBlock::text(rendered)];
    for (mime, b64, alt) in images {
        blocks.push(ToolOutputBlock::image_base64(mime, b64, Some(alt)));
    }
    Ok(ToolOutput::blocks(blocks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_png_header_and_dimensions() {
        // 最小合法 PNG 头（宽 320, 高 240）
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&240u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);

        assert_eq!(detect_image_mime(&png), Some("image/png"));
        assert_eq!(parse_image_dimensions("image/png", &png), Some((320, 240)));
    }

    #[test]
    fn parses_pdf_metadata_and_literal_text() {
        let pdf = b"%PDF-1.7\n1 0 obj << /Type /Page >> endobj\n2 0 obj << /Title (Design Doc) /Author (Medal) >> endobj\nBT (Hello Multimodal World) Tj ET\n";
        let (header, text) = extract_pdf_summary(pdf);
        assert!(header.contains("PDF v1.7"));
        assert!(header.contains("~1 page(s)"));
        assert!(header.contains("Design Doc"));
        assert!(text.contains("Hello Multimodal World"));
    }

    #[test]
    fn parses_ipynb_cells_outputs_and_embedded_images() {
        let nb = r##"{
            "nbformat": 4,
            "metadata": { "kernelspec": { "display_name": "Python 3" } },
            "cells": [
                { "cell_type": "markdown", "source": ["# Title\n", "Summary"] },
                {
                    "cell_type": "code",
                    "execution_count": 3,
                    "source": ["print(42)"],
                    "outputs": [
                        { "output_type": "stream", "name": "stdout", "text": ["42\n"] },
                        { "output_type": "display_data", "data": { "image/png": ["iVBORw0KGgo="] } }
                    ]
                }
            ]
        }"##;
        let (rendered, images) = parse_ipynb_notebook(nb, "demo.ipynb").unwrap();
        assert!(rendered.contains("Python 3"));
        assert!(rendered.contains("Cell 1 (markdown)"));
        assert!(rendered.contains("Cell 2 (code) [In 3]"));
        assert!(rendered.contains("[stdout] 42"));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].0, "image/png");
        assert_eq!(images[0].1, "iVBORw0KGgo=");
    }
}
