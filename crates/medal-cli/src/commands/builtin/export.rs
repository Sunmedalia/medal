use crate::commands::CommandExecContext;
use crate::error::CliError;
use crate::render::CommandSink;
use medal_app::sessions::{Sessions, export as session_export};
use medal_store::JsonlSessionStore;
use std::path::PathBuf;

pub(super) async fn handle_export_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let mut as_json = false;
    let mut target_path: Option<PathBuf> = None;
    if let Some(raw) = arg {
        for tok in raw.split_whitespace() {
            if tok == "--json" {
                as_json = true;
            } else if target_path.is_none() {
                target_path = Some(PathBuf::from(tok));
            }
        }
    }

    let store = JsonlSessionStore::new(&ctx.cfg.session_dir);
    let exported = Sessions {
        active: ctx.handle,
        ephemeral: ctx.cfg.ephemeral,
    }
    .export_with_meta(&store, ctx.session_id, as_json)
    .await?;

    let out_path = session_export::resolve_export_path(
        &ctx.cfg.workspace_root,
        ctx.session_id,
        target_path.as_deref(),
        as_json,
    );
    session_export::write_export_file(&out_path, &exported.content)?;
    ctx.renderer.write_notice(&format!(
        "exported {} entries to {}",
        exported.entry_count,
        out_path.display()
    ))?;
    Ok(())
}

pub use medal_app::sessions::export::render_export_content;
