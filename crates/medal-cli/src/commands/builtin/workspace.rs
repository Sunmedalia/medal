use crate::commands::CommandAction;
use crate::commands::CommandExecContext;
use crate::error::CliError;
use crate::render::CommandSink;
use medal_protocol::PolicyMode;
use std::fmt::Write as _;
use std::path::Path;

use medal_app::review::{parse_safe_diff_args, run_git_capture};

const MAX_DIFF_PREVIEW_LINES: usize = 200;

pub(super) fn handle_diff_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let ws = &ctx.cfg.workspace_root;
    let status = run_git_capture(ws, &["status", "--short"])?;
    let diff_args_owned = parse_safe_diff_args(arg)?;
    let diff_args: Vec<&str> = diff_args_owned.iter().map(String::as_str).collect();
    let diff = run_git_capture(ws, &diff_args)?;

    if status.trim().is_empty() && diff.trim().is_empty() {
        ctx.renderer.write_notice("working tree clean")?;
        return Ok(());
    }

    let mut out = String::new();
    if !status.trim().is_empty() {
        out.push_str("=== git status ===\n");
        out.push_str(status.trim_end());
        out.push('\n');
    }
    if !diff.trim().is_empty() {
        out.push_str("=== git diff ===\n");
        let lines: Vec<&str> = diff.lines().collect();
        for line in lines.iter().take(MAX_DIFF_PREVIEW_LINES) {
            out.push_str(line);
            out.push('\n');
        }
        if lines.len() > MAX_DIFF_PREVIEW_LINES {
            let _ = writeln!(
                out,
                "... [truncated: showing {MAX_DIFF_PREVIEW_LINES} of {} lines]",
                lines.len()
            );
        }
    }
    ctx.renderer.write_plain(out.trim_end())
}

pub(super) async fn handle_review_cmd<S: CommandSink>(
    raw_args: &str,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let mut uncommitted = false;
    let mut base: Option<String> = None;
    let mut commit: Option<String> = None;
    let mut extra = Vec::new();

    let mut tokens = raw_args.split_whitespace();
    while let Some(tok) = tokens.next() {
        match tok {
            "--uncommitted" => uncommitted = true,
            "--base" => {
                base = Some(
                    tokens
                        .next()
                        .ok_or_else(|| CliError::Parse("--base requires a ref".into()))?
                        .to_owned(),
                );
            }
            "--commit" => {
                commit = Some(
                    tokens
                        .next()
                        .ok_or_else(|| CliError::Parse("--commit requires a ref".into()))?
                        .to_owned(),
                );
            }
            other => extra.push(other.to_owned()),
        }
    }

    let ws = ctx.cfg.workspace_root.clone();
    let extra_joined = extra.join(" ");
    let prompt = tokio::task::spawn_blocking(move || {
        prepare_review_prompt(
            &ws,
            uncommitted,
            base.as_deref(),
            commit.as_deref(),
            &extra_joined,
        )
    })
    .await
    .map_err(|err| CliError::Config(format!("review task failed: {err}")))??;

    let temp_mode = (*ctx.policy_mode != PolicyMode::Plan).then_some(PolicyMode::Plan);
    Ok(CommandAction::SubmitPrompt {
        prompt,
        label: Some("review".to_owned()),
        temporary_mode: temp_mode,
        temporary_thinking: None,
        temporary_model: None,
    })
}

/// 收集审查范围，按 CLI 附件规则展开额外说明。
pub fn prepare_review_prompt(
    workspace_root: &Path,
    uncommitted: bool,
    base: Option<&str>,
    commit: Option<&str>,
    extra_instructions: &str,
) -> Result<String, CliError> {
    medal_app::review::prepare_review_prompt(
        workspace_root,
        uncommitted,
        base,
        commit,
        extra_instructions,
        |text| crate::input::expand_at_mentions(text, workspace_root).final_prompt,
    )
    .map_err(Into::into)
}

pub(super) fn handle_init_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &CommandExecContext<'_, S>,
) -> CommandAction {
    let target_name = match arg {
        Some(a) if a.eq_ignore_ascii_case("MEDAL.md") => "MEDAL.md",
        _ => "AGENTS.md",
    };
    let exists = ctx.cfg.workspace_root.join(target_name).exists();
    let action_verb = if exists {
        "review and update"
    } else {
        "create"
    };

    CommandAction::SubmitPrompt {
        prompt: format!(
            "Inspect the repository structure, build/test configuration, coding conventions, and key crates/modules in this workspace, then {action_verb} a concise, practical `{target_name}` at the workspace root. Include exact build/lint/test commands, architecture overview, and important guardrails."
        ),
        label: Some("init".to_owned()),
        temporary_mode: None,
        temporary_thinking: None,
        temporary_model: None,
    }
}

pub(super) fn handle_memory_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if let Some(sub) = arg
        && sub.eq_ignore_ascii_case("reload")
    {
        return Ok(CommandAction::ReloadMemory);
    }

    if ctx.cfg.memory_files.is_empty() {
        ctx.renderer.write_notice(
            "no memory files loaded (checked ~/.medal/{MEDAL,AGENTS}.md and repo {MEDAL,AGENTS,AGENTS.override,CLAUDE}.md)",
        )?;
        return Ok(CommandAction::Continue);
    }

    let mut out = String::from("Loaded instruction/memory files:\n");
    for mem in &ctx.cfg.memory_files {
        let trunc = if mem.truncated { " [truncated]" } else { "" };
        let _ = writeln!(
            out,
            "  - [{}] {} ({} bytes, ~{} tokens){trunc}",
            mem.scope.label(),
            mem.path.display(),
            mem.bytes,
            mem.estimated_tokens
        );
    }
    ctx.renderer.write_plain(out.trim_end())?;
    Ok(CommandAction::Continue)
}
