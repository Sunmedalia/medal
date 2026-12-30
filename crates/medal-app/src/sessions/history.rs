//! 历史会话管理：独立于活跃会话句柄，供独立 CLI、REPL 与 TUI 共用同一套校验、加锁与持久化规则。

use std::time::{SystemTime, UNIX_EPOCH};

use medal_core::{SessionState, SessionStore};
use medal_protocol::{EntryId, EntryPayload, SessionEntry, SessionId, SessionMeta};

use crate::error::AppError;

pub use super::export::render_export_content;

/// 从持久化存储加载的历史会话只读视图（供 CLI `sessions show` 与 REPL `/sessions show` 共用）。
#[derive(Debug, Clone)]
pub struct LoadedSession {
    /// 会话唯一 ID。
    pub session_id: SessionId,
    /// 已回放的完整事件 DAG 状态机。
    pub state: SessionState,
}

impl LoadedSession {
    /// 返回当前活跃分支从根节点到 `HEAD` 的正序条目引用列表。
    pub fn active_branch(&self) -> Result<Vec<&SessionEntry>, AppError> {
        self.state.active_branch().map_err(Into::into)
    }
}

/// 清洗并校验会话标题（拒绝空标题或纯空白标题）。
pub fn normalize_session_title(raw: &str) -> Result<String, AppError> {
    let clean = raw.trim();
    if clean.is_empty() {
        return Err(AppError::Parse(
            "session title must not be empty".to_owned(),
        ));
    }
    Ok(clean.to_owned())
}

/// 按完整 UUID 或唯一字符串前缀解析历史会话 ID。
pub fn resolve_session_id_prefix(
    metas: &[SessionMeta],
    query: &str,
) -> Result<SessionId, AppError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(AppError::Parse("session id cannot be empty".into()));
    }
    if let Ok(exact) = trimmed.parse::<SessionId>() {
        return Ok(exact);
    }
    let needle = trimmed.to_ascii_lowercase();
    let matches: Vec<SessionId> = metas
        .iter()
        .filter(|m| m.id.to_string().to_ascii_lowercase().starts_with(&needle))
        .map(|m| m.id)
        .collect();

    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(AppError::Parse(format!(
            "no session found matching '{trimmed}'"
        ))),
        many => Err(AppError::Parse(format!(
            "ambiguous session prefix '{trimmed}' matched {} sessions",
            many.len()
        ))),
    }
}

/// 按完整 UUID（零目录扫描）或唯一前缀从 [`SessionStore`] 解析历史会话 ID。
pub async fn resolve_session_id(
    store: &dyn SessionStore,
    query: &str,
) -> Result<SessionId, AppError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(AppError::Parse("session id cannot be empty".into()));
    }
    if let Ok(exact) = trimmed.parse::<SessionId>() {
        return Ok(exact);
    }
    let metas = store.list_sessions().await?;
    resolve_session_id_prefix(&metas, trimmed)
}

/// 按完整 UUID 或唯一字符串前缀解析当前活跃分支中的历史节点 [`EntryId`]。
pub fn resolve_entry_id_prefix(branch: &[&SessionEntry], query: &str) -> Result<EntryId, AppError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(AppError::Parse("entry id cannot be empty".into()));
    }
    if let Ok(exact) = trimmed.parse::<EntryId>() {
        return Ok(exact);
    }
    let needle = trimmed.to_ascii_lowercase();
    let matches: Vec<EntryId> = branch
        .iter()
        .filter(|e| e.id.to_string().to_ascii_lowercase().starts_with(&needle))
        .map(|e| e.id)
        .collect();

    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(AppError::Parse(format!(
            "no entry found matching '{trimmed}' in active branch"
        ))),
        many => Err(AppError::Parse(format!(
            "ambiguous entry prefix '{trimmed}' matched {} entries",
            many.len()
        ))),
    }
}

/// 按当前工作区过滤并截断历史会话摘要列表（`include_all == true` 时保留跨工作区会话）。
pub fn filter_sessions<'a>(
    metas: &'a [SessionMeta],
    workspace_root: &str,
    include_all: bool,
    limit: usize,
) -> Vec<&'a SessionMeta> {
    metas
        .iter()
        .filter(|m| {
            include_all
                || m.workspace_root.is_none()
                || m.workspace_root.as_deref() == Some(workspace_root)
        })
        .take(limit)
        .collect()
}

/// 查找最近一次匹配工作区条件的会话 ID（可选排除当前活跃会话 ID）。
pub fn find_last_session_id(
    metas: &[SessionMeta],
    workspace_root: &str,
    include_all: bool,
    exclude_id: Option<SessionId>,
) -> Option<SessionId> {
    metas
        .iter()
        .find(|m| {
            exclude_id != Some(m.id)
                && (include_all || m.workspace_root.as_deref() == Some(workspace_root))
        })
        .map(|m| m.id)
}

/// 只读加载指定历史会话（允许在其他进程活跃写入时安全查看）。
pub async fn load_session(
    store: &dyn SessionStore,
    query: &str,
) -> Result<LoadedSession, AppError> {
    let session_id = resolve_session_id(store, query).await?;
    let entries = store.load_entries(&session_id).await?;
    let state = SessionState::from_entries(session_id, entries)?;
    if state.is_empty() {
        return Err(AppError::Config(format!(
            "session '{session_id}' does not exist or is empty"
        )));
    }
    Ok(LoadedSession { session_id, state })
}

/// 在会话级独占写入锁保护下重命名非活跃持久化会话。
///
/// 若该会话正被另一活跃进程或运行时持有，立即返回 [`medal_core::StoreError::SessionBusy`]，
/// 避免静默制造标题分叉或覆盖。
pub async fn rename_persisted_session(
    store: &dyn SessionStore,
    sid: SessionId,
    title: &str,
) -> Result<String, AppError> {
    let clean = normalize_session_title(title)?;
    let write_lock = store.acquire_write_lock(&sid).await?;
    let entries = store.load_entries(&sid).await?;
    let state = SessionState::from_entries(sid, entries)?;
    if state.is_empty() {
        return Err(AppError::Config(format!(
            "session '{sid}' does not exist or is empty"
        )));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let entry = SessionEntry::new(
        state.head(),
        now,
        EntryPayload::SessionRenamed {
            title: clean.clone(),
        },
    );
    store.append_locked(&write_lock, &entry).await?;
    Ok(clean)
}

/// 按 ID 或唯一前缀解析并重命名持久化会话（供独立 CLI `medal sessions rename` 调用）。
pub async fn rename_session_by_query(
    store: &dyn SessionStore,
    query: &str,
    title: &str,
) -> Result<(SessionId, String), AppError> {
    let clean = normalize_session_title(title)?;
    let sid = resolve_session_id(store, query).await?;
    let renamed = rename_persisted_session(store, sid, &clean).await?;
    Ok((sid, renamed))
}

/// 删除非活跃持久化会话（委托 [`SessionStore::delete_session`] 执行独占锁校验与索引清理）。
pub async fn delete_persisted_session(
    store: &dyn SessionStore,
    sid: SessionId,
) -> Result<(), AppError> {
    store.delete_session(&sid).await.map_err(Into::into)
}

/// 按 ID 或唯一前缀解析并删除持久化会话（供独立 CLI `medal sessions delete` 调用）。
pub async fn delete_session_by_query(
    store: &dyn SessionStore,
    query: &str,
) -> Result<SessionId, AppError> {
    let sid = resolve_session_id(store, query).await?;
    delete_persisted_session(store, sid).await?;
    Ok(sid)
}
