//! Terminal formatting for the shared workspace service.
use crate::{config::ResolvedConfig, error::CliError};
pub(crate) use medal_app::workspace::{Operation, Report, Row, Status};
use medal_core::SessionHandle;
use medal_protocol::PolicyMode;
use medal_tools::FileReadTracker;
pub(crate) trait RowDisplay {
    fn label(&self) -> String;
    fn description(&self) -> String;
}
impl RowDisplay for Row {
    fn label(&self) -> String {
        let kind = if self.change.edit.before.is_some() {
            "M"
        } else {
            "A"
        };
        format!("{kind}  {}", self.change.edit.path.display())
    }
    fn description(&self) -> String {
        let state = match self.status {
            Status::Conflict => "conflict",
            Status::Restored => "restored",
            Status::Ready => "ready",
        };
        let c = &self.change;
        let turns = if c.first == c.last {
            format!("T{}", c.first)
        } else {
            format!("T{}–{}", c.first, c.last)
        };
        let edits = if c.count == 1 { "edit" } else { "edits" };
        format!("{turns} · {} {edits} · {state}", c.count)
    }
}

pub(crate) async fn inspect(
    cfg: &ResolvedConfig,
    mode: PolicyMode,
    handle: &SessionHandle,
    tracker: &std::sync::Arc<FileReadTracker>,
    from: usize,
    op: Operation,
) -> Result<Report, CliError> {
    let mut report =
        medal_bootstrap::workspace::inspect(cfg, mode, handle, tracker, from, op).await?;
    if let Some(diff) = &mut report.diff {
        *diff = crate::render::sanitize_terminal_text(diff);
    }
    Ok(report)
}
