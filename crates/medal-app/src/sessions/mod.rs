//! 会话业务服务：按活跃会话、历史会话管理、恢复与分叉、导出拆分子模块，供 CLI、REPL、TUI 共用。

pub mod active;
pub mod export;
pub mod history;
pub mod resume;

pub use active::Sessions;
pub use export::{
    ExportedSession, default_export_path, export_persisted_session, export_session_by_query,
    render_export_content, resolve_export_path, write_export_file,
};
pub use history::{
    LoadedSession, delete_persisted_session, delete_session_by_query, filter_sessions,
    find_last_session_id, load_session, normalize_session_title, rename_persisted_session,
    rename_session_by_query, resolve_entry_id_prefix, resolve_session_id,
    resolve_session_id_prefix,
};
pub use resume::{
    PreparedResume, ResumeCliOverrides, ResumeConfig, ResumeFileConfig, ResumedSessionSettings,
    prepare_resume_session, prepare_resume_session_with_entry, resolve_resumed_session_settings,
    resolve_resumed_session_settings_from_state,
};
