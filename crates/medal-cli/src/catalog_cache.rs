//! `models.dev` 本地磁盘缓存加载与原子同步管理（Layer 4 组合根独占 I/O 职责）。
//!
//! # 设计意图
//! `medal-provider::catalog` 刻意只做纯 JSON 解析与显式单次 HTTP 拉取，不接触文件系统；
//! 所有的 `~/.medal/cache/models.dev.json` 路径解析、坏缓存容错回退、原子临时文件替换
//! 全部收口在本模块完成，保证启动路径永不因公网不可达而阻塞。

use std::path::Path;
use std::time::Duration;

use medal_provider::{ModelCatalog, fetch_models_dev_json};

use crate::error::CliError;

pub use medal_app::paths::{default_catalog_cache_path, default_medal_home, default_session_dir};

/// 启动时加载合并后的模型目录：内置 2026 兜底目录 + 本地 `models.dev` 缓存叠加。
///
/// 若缓存文件缺失或损坏，记录警告并静默回退到内置目录，绝不阻塞启动。
pub fn load_merged_catalog(cache_path: &Path) -> ModelCatalog {
    load_catalog_with_diagnostic(cache_path).0
}

/// 复用同一次读取与解析的结果供启动诊断和模型解析使用。
pub(crate) fn load_catalog_with_diagnostic(cache_path: &Path) -> (ModelCatalog, Option<String>) {
    let mut catalog = ModelCatalog::builtin();
    let raw = match std::fs::read_to_string(cache_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (catalog, None),
        Err(err) => return (catalog, Some(err.to_string())),
    };
    match ModelCatalog::from_models_dev_json(&raw) {
        Ok(overlay) => {
            catalog.merge_overlay(overlay);
            (catalog, None)
        }
        Err(err) => {
            tracing::warn!(
                path = %cache_path.display(),
                error = %err,
                "ignoring corrupted cached models.dev catalog and falling back to builtins"
            );
            (catalog, Some(err.to_string()))
        }
    }
}

/// 显式从 `https://models.dev/api.json` 拉取最新目录，校验合法后通过临时文件原子落盘。
pub async fn sync_models_dev_cache(cache_path: &Path) -> Result<usize, CliError> {
    Ok(fetch_and_cache_catalog(cache_path).await?.len())
}

/// 后台同步完成后直接使用已校验的目录，避免在 TUI 主线程重新解析大文件。
pub(crate) async fn fetch_and_cache_catalog(cache_path: &Path) -> Result<ModelCatalog, CliError> {
    let raw = fetch_models_dev_json(Duration::from_secs(20)).await?;
    let parsed = ModelCatalog::from_models_dev_json(&raw)?;
    if parsed.is_empty() {
        return Err(CliError::Config(
            "models.dev returned an empty catalog".into(),
        ));
    }
    let parent = cache_path.parent().unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    tokio::fs::write(tmp.path(), raw.as_bytes()).await?;
    tmp.persist(cache_path)
        .map_err(|err| CliError::Io(err.error))?;
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn merges_valid_cache_and_ignores_corrupted_cache() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("models.dev.json");

        // 损坏缓存应回退至内置目录而不崩溃
        std::fs::write(&cache, "not-valid-json{{{").unwrap();
        let (fallback, diagnostic) = load_catalog_with_diagnostic(&cache);
        assert!(diagnostic.is_some());
        assert!(fallback.lookup(None, "claude-sonnet-5-6").is_some());

        // 合法缓存应成功覆盖并补充新模型
        let valid = r#"{
            "custom": {
                "api": "https://example.invalid/v1",
                "npm": "@ai-sdk/openai-compatible",
                "env": ["CUSTOM_API_KEY"],
                "models": {
                    "custom-coder-1": {
                        "name": "Custom Coder 1",
                        "reasoning": true,
                        "tool_call": true,
                        "limit": { "context": 256000, "output": 16384 }
                    }
                }
            }
        }"#;
        std::fs::write(&cache, valid).unwrap();
        let (merged, diagnostic) = load_catalog_with_diagnostic(&cache);
        assert!(diagnostic.is_none());
        assert!(merged.lookup(Some("custom"), "custom-coder-1").is_some());
        assert!(merged.lookup(None, "gpt-6.3-astra").is_some());
    }
}
