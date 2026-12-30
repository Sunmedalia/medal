use super::sessions::active_session_state;
use crate::commands::CommandExecContext;
use crate::error::CliError;
use crate::render::CommandSink;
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

    let state = active_session_state(ctx).await?;
    let branch = state.active_branch()?;
    let content = render_export_content(&state, &branch, as_json)?;

    let short = ctx.session_id.to_string();
    let short_prefix = &short[..short.len().min(8)];
    let ext = if as_json { "json" } else { "md" };
    let out_path = match target_path {
        Some(p) if p.is_absolute() => p,
        Some(p) => ctx.cfg.workspace_root.join(p),
        None => ctx
            .cfg
            .workspace_root
            .join(format!("medal-export-{short_prefix}.{ext}")),
    };

    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_path, content)?;
    ctx.renderer.write_notice(&format!(
        "exported {} entries to {}",
        branch.len(),
        out_path.display()
    ))?;
    Ok(())
}

pub use medal_app::history::render_export_content;
