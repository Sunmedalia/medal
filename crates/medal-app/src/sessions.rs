//! 会话操作由应用层统一校验，具体存储由调用方注入。
use crate::{error::AppError, history::render_export_content};
use medal_core::{SessionHandle, SessionState, SessionStore};
use medal_protocol::SessionId;
#[derive(Debug)]
pub struct Sessions<'a> {
    pub active: &'a SessionHandle,
    pub ephemeral: bool,
}
impl Sessions<'_> {
    /// 校验能否删除指定持久化历史会话（禁止删除当前活跃会话）。
    pub fn validate_delete(&self, sid: SessionId) -> Result<(), AppError> {
        if self.ephemeral {
            return Err(AppError::Config(
                "cannot delete sessions in --ephemeral mode".to_owned(),
            ));
        }
        if sid == self.active.session_id() {
            return Err(AppError::Config(
                "cannot delete the active session; switch to another session first".to_owned(),
            ));
        }
        Ok(())
    }

    /// 重命名任意持久化历史会话（当前活跃会话同步更新运行时标题）。
    pub async fn rename(
        &self,
        store: &dyn SessionStore,
        sid: SessionId,
        title: &str,
    ) -> Result<(), AppError> {
        let clean = title.trim();
        if clean.is_empty() {
            return Err(AppError::Parse(
                "session title must not be empty".to_owned(),
            ));
        }
        if sid == self.active.session_id() {
            self.active.rename_confirmed(clean).await?;
            return Ok(());
        }
        if self.ephemeral {
            return Err(AppError::Config(
                "cannot rename non-active sessions in --ephemeral mode".to_owned(),
            ));
        }

        let entries = store.load_entries(&sid).await?;
        let state = SessionState::from_entries(sid, entries)?;
        if state.is_empty() {
            return Err(AppError::Config(format!(
                "session '{sid}' does not exist or is empty"
            )));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let entry = medal_protocol::SessionEntry::new(
            state.head(),
            now,
            medal_protocol::EntryPayload::SessionRenamed {
                title: clean.to_owned(),
            },
        );
        store.append(&sid, &entry).await?;
        Ok(())
    }

    /// 导出活跃分支，包括尚未落盘的临时会话。
    pub async fn export(
        &self,
        store: &dyn SessionStore,
        sid: SessionId,
        as_json: bool,
    ) -> Result<String, AppError> {
        let entries = if sid == self.active.session_id() {
            self.active.active_branch().await?
        } else {
            if self.ephemeral {
                return Err(AppError::Config(
                    "cannot export non-active sessions in --ephemeral mode".to_owned(),
                ));
            }
            store.load_entries(&sid).await?
        };
        let state = SessionState::from_entries(sid, entries)?;
        let branch = state.active_branch()?;
        render_export_content(&state, &branch, as_json)
    }
}
