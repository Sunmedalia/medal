//! 活跃会话操作（结合运行时 [`SessionHandle`] 与临时模式约束，复用历史/导出服务）。

use medal_core::{SessionHandle, SessionState, SessionStore};
use medal_protocol::SessionId;

use crate::error::AppError;

use super::export::{ExportedSession, export_persisted_session, render_export_content};
use super::history::{
    delete_persisted_session, normalize_session_title, rename_persisted_session, resolve_session_id,
};

/// 面向交互式会话（REPL / TUI / SDK）的统一会话操作入口。
#[derive(Debug)]
pub struct Sessions<'a> {
    /// 当前活跃会话控制句柄。
    pub active: &'a SessionHandle,
    /// 当前是否处于无持久化 `--ephemeral` 模式。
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

    /// 删除非活跃的持久化历史会话（委托存储层执行会话级写入锁校验，阻止删除其他进程正在使用的会话）。
    pub async fn delete(&self, store: &dyn SessionStore, sid: SessionId) -> Result<(), AppError> {
        self.validate_delete(sid)?;
        delete_persisted_session(store, sid).await
    }

    /// 按 ID 或唯一前缀解析并删除非活跃持久化历史会话。
    pub async fn delete_by_query(
        &self,
        store: &dyn SessionStore,
        query: &str,
    ) -> Result<SessionId, AppError> {
        if self.ephemeral {
            return Err(AppError::Config(
                "cannot delete sessions in --ephemeral mode".to_owned(),
            ));
        }
        let sid = resolve_session_id(store, query).await?;
        self.delete(store, sid).await?;
        Ok(sid)
    }

    /// 重命名任意持久化历史会话（当前活跃会话同步更新运行时标题，非活跃会话经写锁安全持久化）。
    pub async fn rename(
        &self,
        store: &dyn SessionStore,
        sid: SessionId,
        title: &str,
    ) -> Result<(), AppError> {
        let clean = normalize_session_title(title)?;
        if sid == self.active.session_id() {
            self.active.rename_confirmed(clean).await?;
            return Ok(());
        }
        if self.ephemeral {
            return Err(AppError::Config(
                "cannot rename non-active sessions in --ephemeral mode".to_owned(),
            ));
        }
        let _ = rename_persisted_session(store, sid, &clean).await?;
        Ok(())
    }

    /// 导出活跃分支（返回条目数与渲染文本），兼容尚未落盘的临时会话与其他进程中的持久化会话。
    pub async fn export_with_meta(
        &self,
        store: &dyn SessionStore,
        sid: SessionId,
        as_json: bool,
    ) -> Result<ExportedSession, AppError> {
        if sid == self.active.session_id() {
            let entries = self.active.active_branch().await?;
            let state = SessionState::from_entries(sid, entries)?;
            let branch = state.active_branch()?;
            let entry_count = branch.len();
            let content = render_export_content(&state, &branch, as_json)?;
            return Ok(ExportedSession {
                session_id: sid,
                entry_count,
                content,
            });
        }
        if self.ephemeral {
            return Err(AppError::Config(
                "cannot export non-active sessions in --ephemeral mode".to_owned(),
            ));
        }
        export_persisted_session(store, sid, as_json).await
    }

    /// 导出活跃分支内容字符串，兼容尚未落盘的临时会话。
    pub async fn export(
        &self,
        store: &dyn SessionStore,
        sid: SessionId,
        as_json: bool,
    ) -> Result<String, AppError> {
        self.export_with_meta(store, sid, as_json)
            .await
            .map(|exported| exported.content)
    }
}
