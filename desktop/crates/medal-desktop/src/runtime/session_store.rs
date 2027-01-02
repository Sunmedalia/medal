//! Async persisted session management wrapping [`JsonlSessionStore`] and `medal_app::sessions`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use medal_app::error::AppError;
use medal_app::paths::default_session_dir;
use medal_app::sessions::export::{
    ExportedSession, export_persisted_session, resolve_export_path, write_export_file,
};
use medal_app::sessions::history::{
    delete_persisted_session, list_filter, rename_persisted_session,
};
use medal_core::StoreError;
use medal_protocol::{SessionId, SessionMeta};
use medal_store::JsonlSessionStore;

use crate::runtime::protocol::SessionListItem;

/// Target format for exporting a persisted session's active branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    /// Human-readable Markdown transcript with headings and fenced code blocks.
    Markdown,
    /// Structured JSON array of active-branch [`medal_protocol::SessionEntry`] records.
    Json,
}

/// Typed error returned by [`DesktopSessionStore`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStoreError {
    /// Target session is locked by another open tab or Medal CLI process.
    SessionBusy {
        /// Conflicting session ID.
        session_id: SessionId,
        /// User-facing diagnostic explaining the write-lock conflict.
        message: String,
    },
    /// Target session does not exist on disk.
    SessionNotFound(SessionId),
    /// Invalid user input (for example an empty session title).
    InvalidInput(String),
    /// Underlying filesystem, serialization, or log corruption failure.
    Storage(String),
}

impl SessionStoreError {
    /// Whether this error represents a cross-tab or cross-process session write-lock conflict.
    pub const fn is_busy(&self) -> bool {
        matches!(self, Self::SessionBusy { .. })
    }
}

impl fmt::Display for SessionStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionBusy { message, .. }
            | Self::InvalidInput(message)
            | Self::Storage(message) => f.write_str(message),
            Self::SessionNotFound(session_id) => write!(f, "session '{session_id}' not found"),
        }
    }
}

impl std::error::Error for SessionStoreError {}

impl From<StoreError> for SessionStoreError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::SessionBusy { session_id } => Self::SessionBusy {
                session_id,
                message: format_session_busy_message(session_id),
            },
            StoreError::SessionNotFound(id) => Self::SessionNotFound(id),
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<AppError> for SessionStoreError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::Store(store_err) => Self::from(store_err),
            AppError::Parse(msg) => Self::InvalidInput(msg),
            other => Self::Storage(other.to_string()),
        }
    }
}

/// Async facade for listing, searching, renaming, deleting, and exporting persisted sessions.
#[derive(Debug, Clone)]
pub struct DesktopSessionStore {
    store: Arc<JsonlSessionStore>,
}

impl DesktopSessionStore {
    /// Construct a session store backed by `session_dir`.
    pub fn new(session_dir: impl Into<PathBuf>) -> Self {
        Self {
            store: Arc::new(JsonlSessionStore::new(session_dir)),
        }
    }

    /// Construct a session store backed by the default `~/.medal/sessions` directory.
    pub fn default_store() -> Self {
        Self::new(default_session_dir())
    }

    /// Return the underlying session directory path.
    pub fn root_dir(&self) -> &Path {
        self.store.root_dir()
    }

    /// List up to `limit` most recently updated sessions, optionally filtered to `workspace_root`.
    ///
    /// When `workspace_root` is `Some(ws)` and `include_all` is `false`, returns sessions bound to
    /// that workspace (plus legacy sessions with no recorded workspace), matching CLI semantics.
    pub async fn list_recent(
        &self,
        workspace_root: Option<&Path>,
        include_all: bool,
        limit: usize,
    ) -> Result<Vec<SessionListItem>, SessionStoreError> {
        let canonical_ws = workspace_root.map(normalize_workspace_string);
        let (_, metas) = self
            .store
            .recent_sessions(limit, move |meta| match canonical_ws.as_deref() {
                Some(ws) => list_filter(ws, include_all)(meta),
                None => true,
            })
            .await?;
        Ok(metas.into_iter().map(SessionListItem::from).collect())
    }

    /// Search persisted sessions by title, session ID prefix, model, or workspace path.
    pub async fn search_sessions(
        &self,
        workspace_root: Option<&Path>,
        include_all: bool,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionListItem>, SessionStoreError> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.list_recent(workspace_root, include_all, limit).await;
        }
        let canonical_ws = workspace_root.map(normalize_workspace_string);
        let (_, metas) = self
            .store
            .recent_sessions(limit, move |meta| {
                let ws_ok = match canonical_ws.as_deref() {
                    Some(ws) => list_filter(ws, include_all)(meta),
                    None => true,
                };
                if !ws_ok {
                    return false;
                }
                session_meta_matches_lower(meta, &needle)
            })
            .await?;
        Ok(metas.into_iter().map(SessionListItem::from).collect())
    }

    /// Rename a non-active persisted session under an exclusive session write lock.
    ///
    /// Returns [`SessionStoreError::SessionBusy`] if another tab or process owns the session lock.
    pub async fn rename_session(
        &self,
        session_id: SessionId,
        title: &str,
    ) -> Result<String, SessionStoreError> {
        rename_persisted_session(self.store.as_ref(), session_id, title)
            .await
            .map_err(Into::into)
    }

    /// Delete a non-active persisted session and its sidecar snapshots.
    ///
    /// Returns [`SessionStoreError::SessionBusy`] if another tab or process owns the session lock.
    pub async fn delete_session(&self, session_id: SessionId) -> Result<(), SessionStoreError> {
        delete_persisted_session(self.store.as_ref(), session_id)
            .await
            .map_err(Into::into)
    }

    /// Read-only export of a session's active branch to Markdown or JSON.
    ///
    /// Safe to run even while the session is open in an active tab or CLI process.
    pub async fn export_session(
        &self,
        session_id: SessionId,
        format: ExportFormat,
    ) -> Result<ExportedSession, SessionStoreError> {
        let as_json = matches!(format, ExportFormat::Json);
        export_persisted_session(self.store.as_ref(), session_id, as_json)
            .await
            .map_err(Into::into)
    }

    /// Export a session's active branch and write it to disk, returning the final output path.
    pub async fn export_session_to_file(
        &self,
        session_id: SessionId,
        workspace_root: &Path,
        explicit_path: Option<&Path>,
        format: ExportFormat,
    ) -> Result<PathBuf, SessionStoreError> {
        let as_json = matches!(format, ExportFormat::Json);
        let exported = self.export_session(session_id, format).await?;
        let target = resolve_export_path(workspace_root, session_id, explicit_path, as_json);
        let target_clone = target.clone();
        tokio::task::spawn_blocking(move || write_export_file(&target_clone, &exported.content))
            .await
            .map_err(|err| {
                SessionStoreError::Storage(format!("export write task failed: {err}"))
            })??;
        Ok(target)
    }
}

/// Filter an in-memory sidebar session list by title, session ID, model, or workspace path.
pub fn filter_session_items(items: &[SessionListItem], query: &str) -> Vec<SessionListItem> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return items.to_vec();
    }
    items
        .iter()
        .filter(|item| session_item_matches_lower(item, &needle))
        .cloned()
        .collect()
}

fn session_meta_matches_lower(meta: &SessionMeta, needle_lower: &str) -> bool {
    if let Some(title) = meta.title.as_deref().filter(|t| !t.trim().is_empty()) {
        if contains_ascii_case_insensitive(title, needle_lower) {
            return true;
        }
    } else {
        let short_id = meta.id.to_string();
        let fallback = format!("session {}", &short_id[..short_id.len().min(8)]);
        if fallback.contains(needle_lower) {
            return true;
        }
    }
    if contains_ascii_case_insensitive(&meta.model, needle_lower) {
        return true;
    }
    if meta
        .id
        .to_string()
        .to_ascii_lowercase()
        .contains(needle_lower)
    {
        return true;
    }
    meta.workspace_root
        .as_deref()
        .is_some_and(|ws| contains_ascii_case_insensitive(ws, needle_lower))
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        return hb.windows(nb.len()).any(|win| {
            win.iter()
                .zip(nb)
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        });
    }
    haystack.to_ascii_lowercase().contains(needle_lower)
}

fn session_item_matches_lower(item: &SessionListItem, needle_lower: &str) -> bool {
    if contains_ascii_case_insensitive(&item.title, needle_lower) {
        return true;
    }
    if item
        .id
        .to_string()
        .to_ascii_lowercase()
        .contains(needle_lower)
    {
        return true;
    }
    if contains_ascii_case_insensitive(&item.model, needle_lower) {
        return true;
    }
    item.workspace_root
        .as_ref()
        .is_some_and(|ws| contains_ascii_case_insensitive(&ws.display().to_string(), needle_lower))
}

fn normalize_workspace_string(workspace_root: &Path) -> String {
    std::fs::canonicalize(workspace_root)
        .unwrap_or_else(|_| workspace_root.to_path_buf())
        .display()
        .to_string()
}

pub(crate) fn format_session_busy_message(session_id: SessionId) -> String {
    let full = session_id.to_string();
    let short = &full[..full.len().min(8)];
    format!(
        "Session {short} is currently open in another tab or Medal process; close it before modifying or resuming."
    )
}

#[cfg(test)]
mod tests {
    use medal_core::SessionStore as _;
    use medal_protocol::{ContentBlock, EntryPayload, PolicyMode, SessionEntry};
    use tempfile::tempdir;

    use super::*;

    async fn seed_session(
        store: &JsonlSessionStore,
        workspace: Option<&Path>,
        title: Option<&str>,
        prompt: &str,
        ts: i64,
    ) -> SessionId {
        let sid = SessionId::new();
        let ws = workspace.map(|p| {
            std::fs::canonicalize(p)
                .unwrap_or_else(|_| p.to_path_buf())
                .display()
                .to_string()
        });
        let root = SessionEntry::new(
            None,
            ts,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: ws,
                thinking: None,
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let user = SessionEntry::new(
            Some(root.id),
            ts + 10,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text(prompt)],
            },
        );
        store.append(&sid, &root).await.expect("append root");
        store.append(&sid, &user).await.expect("append user");
        if let Some(title) = title {
            let renamed = SessionEntry::new(
                Some(user.id),
                ts + 20,
                EntryPayload::SessionRenamed {
                    title: title.to_owned(),
                },
            );
            store.append(&sid, &renamed).await.expect("append rename");
        }
        sid
    }

    #[tokio::test]
    async fn lists_searches_renames_exports_and_deletes_sessions() {
        let dir = tempdir().expect("session dir");
        let ws_a = tempdir().expect("ws_a");
        let ws_b = tempdir().expect("ws_b");
        let raw = JsonlSessionStore::new(dir.path());

        let s1 = seed_session(
            &raw,
            Some(ws_a.path()),
            Some("Refactor GPUI bridge"),
            "help refactor bridge",
            1_000,
        )
        .await;
        let s2 = seed_session(
            &raw,
            Some(ws_b.path()),
            Some("Audit sandbox"),
            "check seatbelt",
            2_000,
        )
        .await;
        let s3 = seed_session(&raw, Some(ws_a.path()), None, "add fuzzy search", 3_000).await;

        let facade = DesktopSessionStore::new(dir.path());

        // Workspace-scoped listing includes ws_a sessions ordered most-recent first.
        let ws_a_list = facade
            .list_recent(Some(ws_a.path()), false, 10)
            .await
            .expect("list ws_a");
        assert_eq!(ws_a_list.len(), 2);
        assert_eq!(ws_a_list[0].id, s3);
        assert_eq!(ws_a_list[1].id, s1);

        // `include_all = true` returns all 3 sessions.
        let all = facade
            .list_recent(Some(ws_a.path()), true, 10)
            .await
            .expect("list all");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, s3);
        assert_eq!(all[1].id, s2);
        assert_eq!(all[2].id, s1);

        // Search by title substring and by session ID prefix.
        let by_title = facade
            .search_sessions(Some(ws_a.path()), true, "gpui", 10)
            .await
            .expect("search by title");
        assert_eq!(by_title.len(), 1);
        assert_eq!(by_title[0].id, s1);

        let id_str = s2.to_string();
        let unique_suffix = &id_str[24..];
        let by_id = filter_session_items(&all, unique_suffix);
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].id, s2);

        // Rename persisted session.
        let renamed = facade
            .rename_session(s1, "Desktop Bridge Implementation")
            .await
            .expect("rename");
        assert_eq!(renamed, "Desktop Bridge Implementation");
        let after_rename = facade
            .search_sessions(None, true, "Desktop Bridge", 10)
            .await
            .expect("search after rename");
        assert_eq!(after_rename.len(), 1);
        assert_eq!(after_rename[0].id, s1);

        // Export Markdown and JSON (in-memory and to disk).
        let md = facade
            .export_session(s1, ExportFormat::Markdown)
            .await
            .expect("export md");
        assert!(md.content.contains("# Desktop Bridge Implementation"));
        assert!(md.content.contains("help refactor bridge"));

        let json_path = facade
            .export_session_to_file(s1, ws_a.path(), None, ExportFormat::Json)
            .await
            .expect("export json file");
        assert!(json_path.is_file());
        let json_raw = std::fs::read_to_string(&json_path).expect("read exported json");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_raw).expect("valid exported json");
        assert!(parsed.as_array().is_some_and(|arr| !arr.is_empty()));

        // Delete session succeeds when unlocked.
        facade.delete_session(s3).await.expect("delete unlocked");
        let remaining = facade.list_recent(None, true, 10).await.expect("list");
        assert_eq!(remaining.len(), 2);
        assert!(!remaining.iter().any(|s| s.id == s3));
    }

    #[tokio::test]
    async fn maps_session_busy_on_locked_delete_and_rename() {
        let dir = tempdir().expect("session dir");
        let raw = JsonlSessionStore::new(dir.path());
        let sid = seed_session(&raw, None, Some("Locked session"), "hi", 1_000).await;

        let lock = raw
            .acquire_write_lock(&sid)
            .await
            .expect("acquire write lock");
        let facade = DesktopSessionStore::new(dir.path());

        let del_err = facade
            .delete_session(sid)
            .await
            .expect_err("delete must fail when locked");
        assert!(del_err.is_busy());
        assert!(matches!(
            del_err,
            SessionStoreError::SessionBusy { session_id, .. } if session_id == sid
        ));

        let ren_err = facade
            .rename_session(sid, "New Title")
            .await
            .expect_err("rename must fail when locked");
        assert!(ren_err.is_busy());

        drop(lock);
        facade
            .delete_session(sid)
            .await
            .expect("delete succeeds after lock release");
    }
}
