//! 会话选择器 CRUD 操作（删除、重命名、导出）。

use medal_protocol::SessionId;
use medal_tui::{ActiveOverlay, TuiEvent};

use crate::tui_bridge::{
    BridgeCtx, build_session_info, current_terminal_width, open_session_picker,
};

pub(crate) async fn handle_delete_session(ctx: &mut BridgeCtx, sid: SessionId) {
    let feedback = match ctx.ctrl.delete_saved_session(sid).await {
        Ok(()) => {
            let full = sid.to_string();
            (
                format!("Deleted session {}", &full[..full.len().min(8)]),
                false,
            )
        }
        Err(err) => (err.to_string(), true),
    };
    refresh_session_picker_with_status(ctx, feedback).await;
}

pub(crate) async fn handle_rename_session(ctx: &mut BridgeCtx, sid: SessionId, title: &str) {
    let feedback = match ctx.ctrl.rename_any_session(sid, title).await {
        Ok(()) => {
            if sid == ctx.ctrl.wired.session_id
                && let Ok(snap) = ctx.ctrl.wired.handle.status().await
            {
                let width = current_terminal_width(&ctx.terminal);
                let info = build_session_info(&ctx.ctrl, &snap).await;
                ctx.state
                    .apply_tui_event(TuiEvent::SessionUpdated(info), width);
            }
            (format!("Renamed session to '{title}'"), false)
        }
        Err(err) => (err.to_string(), true),
    };
    refresh_session_picker_with_status(ctx, feedback).await;
}

pub(crate) async fn handle_export_session(ctx: &mut BridgeCtx, sid: SessionId) {
    let feedback = match ctx.ctrl.export_any_session(sid).await {
        Ok(path) => (format!("Exported to {}", path.display()), false),
        Err(err) => (err.to_string(), true),
    };
    refresh_session_picker_with_status(ctx, feedback).await;
}

async fn refresh_session_picker_with_status(ctx: &mut BridgeCtx, feedback: (String, bool)) {
    let show_all = matches!(
        &ctx.state.overlay,
        Some(ActiveOverlay::SessionPicker(sp)) if sp.picker.show_all
    );
    let _ = open_session_picker(ctx).await;
    if let Some(ActiveOverlay::SessionPicker(sp)) = &mut ctx.state.overlay {
        sp.picker.show_all = show_all;
        sp.refilter();
        sp.status_msg = Some(feedback);
    }
}
