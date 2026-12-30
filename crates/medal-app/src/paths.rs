use std::path::PathBuf;
/// 返回默认 `medal` 状态根目录（优先 `$HOME/.medal`，不可得时退回 `.medal`）。
pub fn default_medal_home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map_or_else(
            || PathBuf::from(".medal"),
            |h| PathBuf::from(h).join(".medal"),
        )
}

/// 返回默认的 `models.dev` 本地 JSON 缓存路径（`<medal_home>/cache/models.dev.json`）。
pub fn default_catalog_cache_path() -> PathBuf {
    default_medal_home().join("cache").join("models.dev.json")
}

/// 返回默认的 JSONL 会话日志存放目录（`<medal_home>/sessions`）。
pub fn default_session_dir() -> PathBuf {
    default_medal_home().join("sessions")
}
