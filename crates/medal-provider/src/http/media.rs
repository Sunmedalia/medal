use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use medal_protocol::{ContentBlock, MediaSource, ToolOutputBlock};
use ring::digest::{SHA256, digest};

/// 允许从本地外置 `BlobRef` 加载的最大媒体字节数（20 MiB）。
const MAX_MEDIA_BLOB_BYTES: u64 = 20 * 1024 * 1024;

/// 将 [`MediaSource`] 解析为标准 Base64 编码字符串（支持内联 Base64 与经 SHA-256 完整性校验的本地 `BlobRef`）。
///
/// # 安全防线
/// 读取 `BlobRef.path` 前强制校验：
/// 1. `blob_id` 必须是 64 位小写十六进制 SHA-256 摘要；
/// 2. 目标文件名必须以 `blob_id` 开头、为常规文件且大小不超过 20 MiB；
/// 3. 读取后重新计算 SHA-256 并与 `blob_id` 精确比对，彻底杜绝篡改 JSONL 路径窃取宿主任意文件。
pub(crate) fn resolve_media_to_base64(source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::Base64 { data } => Some(data.clone()),
        MediaSource::BlobRef {
            blob_id,
            path: Some(path),
            ..
        } => {
            if blob_id.len() != 64
                || !blob_id
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return None;
            }
            let p = std::path::Path::new(path);
            let file_name = p.file_name().and_then(|n| n.to_str())?;
            if !file_name.starts_with(blob_id.as_str()) {
                return None;
            }
            let meta = std::fs::metadata(p).ok()?;
            if !meta.is_file() || meta.len() > MAX_MEDIA_BLOB_BYTES {
                return None;
            }
            let bytes = std::fs::read(p).ok()?;
            let actual = sha256_hex(&bytes);
            if actual != *blob_id {
                return None;
            }
            Some(BASE64.encode(bytes))
        }
        _ => None,
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut out = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 将 [`MediaSource`] 解析为 `data:<media_type>;base64,<data>` 或远端 URL（适用于 OpenAI 视觉接口）。
pub(crate) fn resolve_media_to_data_url(media_type: &str, source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::Url { url } => Some(url.clone()),
        other => {
            resolve_media_to_base64(other).map(|b64| format!("data:{media_type};base64,{b64}"))
        }
    }
}

/// 将 `ToolOutputBlock` 列表拼接为发往厂商的纯文本表示。
pub(crate) fn render_tool_output_text(blocks: &[ToolOutputBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            ToolOutputBlock::Text { text } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            ToolOutputBlock::Image {
                media_type,
                source,
                alt_text,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                let kb = source.approx_byte_len().div_ceil(1024);
                if let Some(alt) = alt_text {
                    let _ = write!(out, "[image attached: {alt} ({media_type}, ~{kb} KiB)]");
                } else {
                    let _ = write!(out, "[image attached: {media_type}, ~{kb} KiB]");
                }
            }
            ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                ..
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                let label = title.as_deref().unwrap_or(uri.as_str());
                let _ = write!(out, "[resource: {label} ({media_type})]");
                if let Some(body) = text
                    && !body.trim().is_empty()
                {
                    out.push('\n');
                    out.push_str(body);
                }
            }
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                if let Some(path) = spill_path {
                    let _ = write!(
                        out,
                        "[output truncated: kept {kept_bytes} of {original_bytes} bytes; full output saved at {path} — use read_file or grep on this path to inspect omitted sections]"
                    );
                } else {
                    let _ = write!(
                        out,
                        "[output truncated: kept {kept_bytes} of {original_bytes} bytes]"
                    );
                }
            }
            _ => {}
        }
    }
    out
}

/// 为缺少原生 `is_error` 字段的协议（OpenAI Chat / Responses）渲染工具输出，并在 `is_error == true`
/// 时显式附加 `[ERROR]` 前缀，确保模型准确感知工具失败状态。
pub(crate) fn render_tool_output_with_status(blocks: &[ToolOutputBlock], is_error: bool) -> String {
    let text = render_tool_output_text(blocks);
    if !is_error {
        return text;
    }
    if text.is_empty() {
        "[ERROR]".to_owned()
    } else if text.starts_with("[ERROR]") {
        text
    } else {
        format!("[ERROR]\n{text}")
    }
}

/// 拼接消息内所有文本块（供纯文本字段使用）。
pub(crate) fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// 拼接消息内所有未脱敏的推理思考文本块（用于 DeepSeek 等兼容端点的 `reasoning_content` 历史回传）。
pub(crate) fn join_thinking_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Thinking {
            text,
            redacted: false,
            ..
        } = block
            && !text.is_empty()
        {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}
