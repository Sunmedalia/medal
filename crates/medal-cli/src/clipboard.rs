//! 跨平台剪贴板图片捕获（零 `unsafe`）：支持 macOS (`pngpaste` / `osascript`) 与 Linux (`wl-paste` / `xclip`)。

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use medal_protocol::ContentBlock;
use medal_tools::multimodal::{MAX_IMAGE_BYTES, detect_image_mime, parse_image_dimensions};
use tempfile::NamedTempFile;

use crate::error::CliError;

/// 从系统剪贴板捕获并校验后的图片载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    /// 经魔数校验后的 MIME 类型（如 `"image/png"`）。
    pub media_type: String,
    /// 原始图片字节。
    pub bytes: Vec<u8>,
    /// 可选解析出的像素宽高 `(width, height)`。
    pub dimensions: Option<(u32, u32)>,
}

impl ClipboardImage {
    /// 从原始字节构造并校验图片格式与大小上限。
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, CliError> {
        if bytes.is_empty() {
            return Err(CliError::Config(
                "clipboard does not contain image data".into(),
            ));
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(CliError::Config(format!(
                "clipboard image is {} bytes, exceeding the {MAX_IMAGE_BYTES}-byte limit",
                bytes.len()
            )));
        }
        let mime = detect_image_mime(&bytes).ok_or_else(|| {
            CliError::Config("clipboard data is not a valid PNG/JPEG/GIF/WebP image".into())
        })?;
        let dimensions = parse_image_dimensions(mime, &bytes);
        Ok(Self {
            media_type: mime.to_owned(),
            bytes,
            dimensions,
        })
    }

    /// 转换为标准多模态 [`ContentBlock::Image`]。
    pub fn to_content_block(&self) -> ContentBlock {
        ContentBlock::image_base64(&self.media_type, BASE64.encode(&self.bytes))
    }

    /// 面向终端展示的简洁图片摘要（如 `"clipboard image (image/png, 1280x720, 42 KiB)"`）。
    pub fn summary(&self) -> String {
        let dims = self
            .dimensions
            .map(|(w, h)| format!(", {w}x{h}"))
            .unwrap_or_default();
        let kb = self.bytes.len().div_ceil(1024);
        format!("clipboard image ({}{dims}, {kb} KiB)", self.media_type)
    }
}

/// 尝试从当前操作系统剪贴板读取图片（无图片时返回 `Ok(None)`）。
pub fn read_clipboard_image() -> Result<Option<ClipboardImage>, CliError> {
    #[cfg(target_os = "macos")]
    {
        read_macos_clipboard_image()
    }
    #[cfg(target_os = "linux")]
    {
        read_linux_clipboard_image()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
fn read_macos_clipboard_image() -> Result<Option<ClipboardImage>, CliError> {
    use std::process::Command;

    // 优先使用轻量快速的 pngpaste（如已安装）
    if let Ok(output) = Command::new("pngpaste").arg("-").output()
        && output.status.success()
        && !output.stdout.is_empty()
    {
        return ClipboardImage::from_bytes(output.stdout).map(Some);
    }

    // 回退到 macOS 内置 osascript 将剪贴板 PNG 导出到私有临时文件
    let tmp = NamedTempFile::new()?;
    let tmp_path = tmp.path();
    let script = format!(
        r#"try
set imgData to the clipboard as «class PNGf»
set f to open for access POSIX file "{}" with write permission
set eof f to 0
write imgData to f
close access f
return "OK"
on error
return "NO_IMAGE"
end try"#,
        escape_applescript_path(tmp_path)
    );
    let output = Command::new("osascript").arg("-e").arg(script).output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim() != "OK" {
        return Ok(None);
    }
    let bytes = std::fs::read(tmp_path)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    ClipboardImage::from_bytes(bytes).map(Some)
}

#[cfg(target_os = "macos")]
fn escape_applescript_path(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

#[cfg(target_os = "linux")]
fn read_linux_clipboard_image() -> Result<Option<ClipboardImage>, CliError> {
    use std::process::Command;

    // 优先 Wayland (wl-paste)，其次 X11 (xclip)
    for (bin, args) in [
        ("wl-paste", &["--no-newline", "--type", "image/png"][..]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"][..],
        ),
    ] {
        if let Ok(output) = Command::new(bin).args(args).output()
            && output.status.success()
            && !output.stdout.is_empty()
            && detect_image_mime(&output.stdout).is_some()
        {
            return ClipboardImage::from_bytes(output.stdout).map(Some);
        }
    }
    let _ = Path::new("");
    let _ = NamedTempFile::new;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_clipboard_png_and_converts_to_content_block() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&32u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);

        let img = ClipboardImage::from_bytes(png).unwrap();
        assert_eq!(img.media_type, "image/png");
        assert_eq!(img.dimensions, Some((64, 32)));
        assert!(img.summary().contains("64x32"));
        assert!(matches!(
            img.to_content_block(),
            ContentBlock::Image { media_type, .. } if media_type == "image/png"
        ));

        assert!(ClipboardImage::from_bytes(b"not an image".to_vec()).is_err());
    }
}
