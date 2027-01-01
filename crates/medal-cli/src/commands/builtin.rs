//! 内建斜杠命令分发与帮助。

use crate::commands::CommandAction;
use crate::commands::CommandCategory;
use crate::commands::CommandExecContext;
use crate::commands::CommandMeta;
use crate::error::CliError;
use crate::render::CommandSink;
use std::fmt::Write as _;

mod catalog;
mod diagnostics;
mod export;
mod sessions;
mod settings;
mod workspace;
pub use catalog::builtin_command_metas;
pub use diagnostics::{collect_doctor_report, collect_doctor_report_async};
pub(crate) use diagnostics::{current_git_branch, current_git_branch_async};
pub use export::render_export_content;
pub use settings::{format_config_report, format_sandbox_report};
pub use workspace::{format_skill_detail, format_skills_list, prepare_review_prompt};

/// 分派执行内建斜杠命令。
#[allow(clippy::too_many_lines)]
pub async fn execute_builtin<S: CommandSink>(
    name: &str,
    args: &str,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let trimmed_opt = (!args.trim().is_empty()).then(|| args.trim().to_owned());

    match name {
        "exit" => Ok(CommandAction::Exit),
        "new" => Ok(CommandAction::NewSession {
            model_override: trimmed_opt,
        }),
        "resume" => sessions::handle_resume_cmd(trimmed_opt.as_deref(), ctx).await,
        "sessions" => {
            sessions::handle_sessions_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "fork" => {
            sessions::handle_fork_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "changes" => sessions::handle_changes_cmd(args.trim(), ctx).await,
        "rewind" => sessions::handle_rewind_cmd(trimmed_opt.as_deref(), ctx).await,
        "rename" => {
            sessions::handle_rename_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "export" => {
            export::handle_export_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "model" => settings::handle_model_cmd(trimmed_opt.as_deref(), ctx).await,
        "models" => settings::handle_models_slash_cmd(trimmed_opt.as_deref(), ctx),
        "login" => Ok(CommandAction::OpenAuth {
            provider_id: trimmed_opt,
        }),
        "logout" => Ok(CommandAction::LogoutProvider {
            provider_id: trimmed_opt,
        }),
        "settings" => Ok(CommandAction::OpenSettings),
        "fullscreen" => settings::handle_fullscreen_cmd(trimmed_opt.as_deref()),
        "statusbar" => settings::handle_statusbar_cmd(trimmed_opt.as_deref(), ctx),
        "effort" => {
            settings::handle_effort_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "mode" => settings::handle_mode_cmd(trimmed_opt.as_deref(), ctx),
        "yolo" => settings::handle_yolo_cmd(trimmed_opt.as_deref()),
        "plan" => settings::handle_plan_cmd(trimmed_opt.as_deref(), ctx),
        "approver" => settings::handle_approver(trimmed_opt.as_deref(), ctx).await,
        "approvals" => settings::show_approvals(ctx).await,
        "permissions" => settings::handle_permissions_cmd(trimmed_opt.as_deref(), ctx).await,
        "sandbox" => settings::handle_sandbox_cmd(trimmed_opt.as_deref(), ctx),
        "compact" => {
            sessions::handle_compact_cmd(trimmed_opt, ctx).await?;
            Ok(CommandAction::Continue)
        }
        "context" => {
            diagnostics::handle_context_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "cost" => {
            diagnostics::handle_cost_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "status" => {
            diagnostics::handle_status_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "todos" => {
            diagnostics::handle_todos_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "bg" => {
            diagnostics::handle_bg_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "diff" => {
            workspace::handle_diff_cmd(trimmed_opt.as_deref(), ctx)?;
            Ok(CommandAction::Continue)
        }
        "review" => workspace::handle_review_cmd(args, ctx).await,
        "init" => Ok(workspace::handle_init_cmd(trimmed_opt.as_deref(), ctx)),
        "memory" => workspace::handle_memory_cmd(trimmed_opt.as_deref(), ctx),
        "skills" => workspace::handle_skills_cmd(trimmed_opt.as_deref(), ctx),
        "paste-image" => {
            ctx.renderer.write_notice(
                "/paste-image attaches clipboard screenshots directly in interactive TUI; in REPL you can also reference local images via @screenshot.png",
            )?;
            Ok(CommandAction::Continue)
        }
        "tools" => {
            diagnostics::handle_tools_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "config" => settings::handle_config_slash_cmd(trimmed_opt.as_deref(), ctx),
        "doctor" => diagnostics::handle_doctor_slash_cmd(trimmed_opt.as_deref(), ctx).await,
        "help" => {
            handle_help_cmd(trimmed_opt.as_deref(), ctx)?;
            Ok(CommandAction::Continue)
        }
        other => {
            ctx.renderer
                .write_notice(&format!("unhandled command '/{other}'"))?;
            Ok(CommandAction::Continue)
        }
    }
}

fn handle_help_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    if let Some(target) = arg {
        if let Some(m) = ctx.registry.lookup(target) {
            let alias_str = if m.aliases.is_empty() {
                String::new()
            } else {
                format!(" (aliases: /{})", m.aliases.join(", /"))
            };
            let mut text = format!("/{}{alias_str}\n{}", m.name, m.usage);
            if !text.ends_with('\n') {
                text.push('\n');
            }
            return ctx.renderer.write_plain(text.trim_end());
        }
        return ctx.renderer.write_notice(&format!(
            "unknown command '/{target}'; run /help to list all commands"
        ));
    }

    let mut grouped: std::collections::BTreeMap<CommandCategory, Vec<&CommandMeta>> =
        std::collections::BTreeMap::new();
    for cmd in ctx.registry.all_commands() {
        grouped.entry(cmd.category).or_default().push(cmd);
    }

    let mut out = String::from("Slash commands (type /help <command> for details):\n");
    for (cat, list) in grouped {
        let _ = writeln!(out, "\n  [{}]", cat.title());
        for m in list {
            let hint = m
                .arg_hint
                .as_deref()
                .map_or_else(String::new, |h| format!(" {h}"));
            let left = format!("/{}{hint}", m.name);
            let _ = writeln!(out, "    {left:<34} {}", m.summary);
        }
    }
    out.push_str("\n  Shortcuts:\n");
    out.push_str("    @<path>                        Attach workspace file or directory listing\n");
    out.push_str(
        "    !<command>                     Run local shell command directly (0 tokens)\n",
    );
    out.push_str(
        "    Tab                            Autocomplete /commands, arguments, and @paths\n",
    );
    out.push_str("    Trailing \\ or ```              Continue multiline input\n");
    ctx.renderer.write_plain(out.trim_end())
}
