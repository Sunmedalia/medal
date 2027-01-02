//! 内容寻址多模态 Blob 外置存储（基于 SHA-256），防止大图与 PDF 膨胀 JSONL 会话日志。

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use medal_core::StoreError;
use medal_protocol::{ContentBlock, MediaSource, ToolOutputBlock};
use ring::digest::{SHA256, digest};

/// 默认超过该字节阈值（64 KiB）的内联 Base64 媒体会自动外置为 [`MediaSource::BlobRef`]。
pub const DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES: usize = 64 * 1024;
/// 单个外置 Blob 允许读取的最大字节数（20 MiB，防止畸形或恶意引用 OOM）。
pub(crate) const MAX_BLOB_READ_BYTES: u64 = 20 * 1024 * 1024;

/// 基于本地文件系统的内容寻址多模态 Blob 存储。
#[derive(Debug, Clone)]
pub struct FileBlobStore {
    root: PathBuf,
}

fn blob_io(err: &std::io::Error) -> StoreError {
    StoreError::Io {
        message: format!("failed to persist blob: {err}"),
    }
}

impl FileBlobStore {
    /// 创建指向 `root` 目录的 Blob 存储（目录会在首次写入时按需创建）。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 返回 Blob 存储根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 将原始字节按 SHA-256 内容寻址落盘，返回可直接持久化进 JSONL 的 [`MediaSource::BlobRef`]。
    pub fn put_bytes(&self, bytes: &[u8], media_type: &str) -> Result<MediaSource, StoreError> {
        let blob_id = sha256_hex(bytes);
        self.put_bytes_with_hash(bytes, blob_id, media_type)
    }

    pub(crate) fn put_bytes_with_hash(
        &self,
        bytes: &[u8],
        blob_id: String,
        media_type: &str,
    ) -> Result<MediaSource, StoreError> {
        let ext = extension_for_media_type(media_type);
        let bucket = self.root.join(&blob_id[..2]);
        let target = bucket.join(format!("{blob_id}.{ext}"));
        if !target.exists() {
            std::fs::create_dir_all(&bucket).map_err(|err| StoreError::Io {
                message: format!("failed to create blob dir '{}': {err}", bucket.display()),
            })?;
            // 同一进程中并发写相同内容时，每个写入方必须拥有独立临时文件。
            let mut tmp = tempfile::NamedTempFile::new_in(&bucket).map_err(|err| blob_io(&err))?;
            tmp.write_all(bytes).map_err(|err| blob_io(&err))?;
            tmp.as_file().sync_data().map_err(|err| blob_io(&err))?;
            match tmp.persist_noclobber(&target) {
                Ok(_) => crate::index::sync_dir_best_effort(&bucket),
                Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => return Err(blob_io(&err.error)),
            }
        }
        Ok(MediaSource::BlobRef {
            blob_id,
            byte_len: bytes.len(),
            path: Some(target.display().to_string()),
        })
    }

    /// 从 [`MediaSource`] 读取原始字节（支持内联 Base64 与外置 `BlobRef`）。
    pub fn load_bytes(&self, source: &MediaSource) -> Result<Vec<u8>, StoreError> {
        match source {
            MediaSource::Base64 { data } => {
                BASE64
                    .decode(data)
                    .map_err(|err| StoreError::Serialization {
                        message: format!("invalid inline base64 media: {err}"),
                    })
            }
            MediaSource::BlobRef { blob_id, path, .. } => {
                if !is_valid_sha256_hex(blob_id) {
                    return Err(StoreError::Serialization {
                        message: format!("invalid blob_id digest '{blob_id}'"),
                    });
                }
                if let Some(p) = path {
                    let candidate = Path::new(p);
                    if let Ok(bytes) = read_verified_blob_file(candidate, blob_id) {
                        return Ok(bytes);
                    }
                }
                let bucket = self.root.join(&blob_id[..2]);
                if let Ok(entries) = std::fs::read_dir(&bucket) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        if name.to_string_lossy().starts_with(blob_id) {
                            return read_verified_blob_file(&entry.path(), blob_id);
                        }
                    }
                }
                Err(StoreError::Io {
                    message: format!("blob '{blob_id}' not found in '{}'", self.root.display()),
                })
            }
            MediaSource::Url { url } => Err(StoreError::Io {
                message: format!("cannot read remote URL '{url}' from local blob store"),
            }),
            _ => Err(StoreError::Serialization {
                message: "unsupported MediaSource variant".to_owned(),
            }),
        }
    }

    /// 将超过 `threshold_bytes` 的内联 Base64 媒体自动外置为 [`MediaSource::BlobRef`]。
    pub fn offload_media_source(
        &self,
        source: &mut MediaSource,
        media_type: &str,
        threshold_bytes: usize,
    ) -> Result<bool, StoreError> {
        let approx = source.approx_byte_len();
        let MediaSource::Base64 { data } = source else {
            return Ok(false);
        };
        if approx < threshold_bytes {
            return Ok(false);
        }
        let decoded = BASE64
            .decode(data.as_bytes())
            .map_err(|err| StoreError::Serialization {
                message: format!("invalid base64 payload during blob offload: {err}"),
            })?;
        if decoded.len() < threshold_bytes {
            return Ok(false);
        }
        *source = self.put_bytes(&decoded, media_type)?;
        Ok(true)
    }

    /// 批量外置消息内容块中的大体积图片与文档，避免写入 JSONL 时膨胀。
    pub fn offload_content_blocks(
        &self,
        blocks: &mut [ContentBlock],
        threshold_bytes: usize,
    ) -> Result<usize, StoreError> {
        let mut count = 0usize;
        for block in blocks {
            match block {
                ContentBlock::Image {
                    media_type, source, ..
                }
                | ContentBlock::Document {
                    media_type, source, ..
                } => {
                    count += usize::from(self.offload_media_source(
                        source,
                        media_type,
                        threshold_bytes,
                    )?);
                }
                ContentBlock::ToolResult { content, .. } => {
                    count += self.offload_tool_output_blocks(content, threshold_bytes)?;
                }
                _ => {}
            }
        }
        Ok(count)
    }

    /// 批量外置工具输出块中的大体积图片与资源。
    pub fn offload_tool_output_blocks(
        &self,
        blocks: &mut [ToolOutputBlock],
        threshold_bytes: usize,
    ) -> Result<usize, StoreError> {
        let mut count = 0usize;
        for block in blocks {
            match block {
                ToolOutputBlock::Image {
                    media_type, source, ..
                } => {
                    count += usize::from(self.offload_media_source(
                        source,
                        media_type,
                        threshold_bytes,
                    )?);
                }
                ToolOutputBlock::Resource {
                    media_type,
                    source: Some(src),
                    ..
                } => {
                    count +=
                        usize::from(self.offload_media_source(src, media_type, threshold_bytes)?);
                }
                _ => {}
            }
        }
        Ok(count)
    }
}

/// 纯内存内容寻址 Blob 存储（适用于单测与 `--ephemeral` 无落盘会话）。
#[derive(Debug, Default)]
pub struct MemoryBlobStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryBlobStore {
    /// 创建空的内存 Blob 存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 存储原始字节并返回 [`MediaSource::BlobRef`]。
    pub fn put_bytes(&self, bytes: &[u8]) -> MediaSource {
        let blob_id = sha256_hex(bytes);
        if let Ok(mut guard) = self.blobs.lock() {
            guard
                .entry(blob_id.clone())
                .or_insert_with(|| bytes.to_vec());
        }
        MediaSource::BlobRef {
            blob_id,
            byte_len: bytes.len(),
            path: None,
        }
    }

    /// 按 `blob_id` 取回原始字节。
    pub fn get_bytes(&self, blob_id: &str) -> Option<Vec<u8>> {
        self.blobs.lock().ok()?.get(blob_id).cloned()
    }
}

/// 判断字符串是否为合法的 64 位小写十六进制 SHA-256 摘要。
pub(crate) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn read_verified_blob_file(
    path: &Path,
    expected_blob_id: &str,
) -> Result<Vec<u8>, StoreError> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !file_name.starts_with(expected_blob_id) {
        return Err(StoreError::Serialization {
            message: format!(
                "blob path '{}' does not match content-addressed id '{expected_blob_id}'",
                path.display()
            ),
        });
    }
    let meta = std::fs::metadata(path).map_err(|err| StoreError::Io {
        message: format!("failed to stat blob '{}': {err}", path.display()),
    })?;
    if !meta.is_file() || meta.len() > MAX_BLOB_READ_BYTES {
        return Err(StoreError::Io {
            message: format!(
                "blob '{}' is not a regular file within the {MAX_BLOB_READ_BYTES}-byte limit",
                path.display()
            ),
        });
    }
    let bytes = std::fs::read(path).map_err(|err| StoreError::Io {
        message: format!("failed to read blob '{}': {err}", path.display()),
    })?;
    if sha256_hex(&bytes) != expected_blob_id {
        return Err(StoreError::Serialization {
            message: format!(
                "blob '{}' failed SHA-256 integrity verification",
                path.display()
            ),
        });
    }
    Ok(bytes)
}

/// 流式校验已落盘 Blob 与内存期望字节完全一致，避免去重命中时分配完整缓冲并重复计算 SHA-256。
pub(crate) fn verify_blob_file_matches(
    path: &Path,
    expected_blob_id: &str,
    expected_bytes: &[u8],
) -> Result<(), StoreError> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !file_name.starts_with(expected_blob_id) {
        return Err(StoreError::Serialization {
            message: format!(
                "blob path '{}' does not match content-addressed id '{expected_blob_id}'",
                path.display()
            ),
        });
    }
    let mut file = std::fs::File::open(path).map_err(|err| StoreError::Io {
        message: format!("failed to open blob '{}': {err}", path.display()),
    })?;
    let meta = file.metadata().map_err(|err| StoreError::Io {
        message: format!("failed to stat blob '{}': {err}", path.display()),
    })?;
    if !meta.is_file() || meta.len() > MAX_BLOB_READ_BYTES {
        return Err(StoreError::Io {
            message: format!(
                "blob '{}' is not a regular file within the {MAX_BLOB_READ_BYTES}-byte limit",
                path.display()
            ),
        });
    }
    let expected_len = u64::try_from(expected_bytes.len()).unwrap_or(u64::MAX);
    if meta.len() != expected_len {
        return Err(StoreError::Serialization {
            message: format!(
                "blob '{}' failed SHA-256 integrity verification",
                path.display()
            ),
        });
    }
    let mut buf = [0u8; 16 * 1024];
    let mut offset = 0usize;
    loop {
        let n = match file.read(&mut buf) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(StoreError::Io {
                    message: format!("failed to read blob '{}': {err}", path.display()),
                });
            }
        };
        if n == 0 {
            break;
        }
        let end = offset.saturating_add(n);
        if end > expected_bytes.len() || buf[..n] != expected_bytes[offset..end] {
            return Err(StoreError::Serialization {
                message: format!(
                    "blob '{}' failed SHA-256 integrity verification",
                    path.display()
                ),
            });
        }
        offset = end;
    }
    if offset != expected_bytes.len() {
        return Err(StoreError::Serialization {
            message: format!(
                "blob '{}' failed SHA-256 integrity verification",
                path.display()
            ),
        });
    }
    Ok(())
}

/// 计算字节切片的 lowercase 十六进制 SHA-256 摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let d = digest(&SHA256, bytes);
    let mut out = String::with_capacity(d.as_ref().len() * 2);
    for &b in d.as_ref() {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

fn extension_for_media_type(media_type: &str) -> &'static str {
    match media_type.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "application/x-ipynb+json" => "ipynb",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn file_blob_store_deduplicates_offloads_and_reloads() {
        let dir = tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("blobs"));
        let payload = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 42, 99];
        let b64 = BASE64.encode(&payload);

        let mut blocks = vec![ContentBlock::image_base64("image/png", b64)];
        let offloaded = store.offload_content_blocks(&mut blocks, 4).unwrap();
        assert_eq!(offloaded, 1);

        let ContentBlock::Image { source, .. } = &blocks[0] else {
            panic!("expected image block");
        };
        assert!(matches!(
            source,
            MediaSource::BlobRef {
                byte_len: 10,
                path: Some(_),
                ..
            }
        ));
        let loaded = store.load_bytes(source).unwrap();
        assert_eq!(loaded, payload);

        // 内容寻址去重：相同字节写入产生同一个 blob_id
        let second = store.put_bytes(&payload, "image/png").unwrap();
        assert_eq!(second, *source);

        // 安全防线：伪造路径或摘要不匹配的 BlobRef 必须被拒绝，杜绝任意文件读取
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"top-secret").unwrap();
        let tampered = MediaSource::BlobRef {
            blob_id: "0".repeat(64),
            byte_len: 10,
            path: Some(secret.display().to_string()),
        };
        assert!(store.load_bytes(&tampered).is_err());
    }
}
