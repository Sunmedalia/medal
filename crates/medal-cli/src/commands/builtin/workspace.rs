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

pub(super) fn handle_skills_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if let Some(raw) = arg {
        let mut parts = raw.split_whitespace();
        let sub = parts.next().unwrap_or("");
        if sub.eq_ignore_ascii_case("reload") {
            if parts.next().is_some() {
                return Err(CliError::Parse("usage: /skills reload".to_owned()));
            }
            return Ok(CommandAction::ReloadSkills);
        }
        if sub.eq_ignore_ascii_case("show") {
            let Some(name) = parts.next() else {
                return Err(CliError::Parse("usage: /skills show <name>".to_owned()));
            };
            if parts.next().is_some() {
                return Err(CliError::Parse("usage: /skills show <name>".to_owned()));
            }
            let report = format_skill_detail(&ctx.cfg.skills, name)?;
            ctx.renderer.write_plain(&report)?;
            return Ok(CommandAction::Continue);
        }
        if !sub.eq_ignore_ascii_case("list") {
            return Err(CliError::Parse(format!(
                "unknown /skills subcommand '{sub}'; expected list, show <name>, or reload"
            )));
        }
        if parts.next().is_some() {
            return Err(CliError::Parse("usage: /skills list".to_owned()));
        }
    }

    if !ctx.cfg.load_skills {
        ctx.renderer
            .write_notice("skills discovery is disabled (--no-skills or load_skills = false)")?;
        return Ok(CommandAction::Continue);
    }

    if ctx.cfg.skills.is_empty() {
        ctx.renderer.write_notice(
            "no skills discovered (checked ~/.{agents,claude,medal}/skills/*/SKILL.md and repo .{agents,claude,medal}/skills/*/SKILL.md)",
        )?;
        return Ok(CommandAction::Continue);
    }

    ctx.renderer
        .write_plain(&format_skills_list(&ctx.cfg.skills))?;
    Ok(CommandAction::Continue)
}

/// 格式化已发现 Agent Skills 列表（供 `/skills list` 与 `medal skills list` 共用）。
pub fn format_skills_list(skills: &[crate::skills::Skill]) -> String {
    let mut out = format!("Discovered Agent Skills ({} total):\n", skills.len());
    for skill in skills {
        let mut flags = Vec::new();
        if skill.disable_model_invocation {
            flags.push("manual-only".to_owned());
        }
        if !skill.user_invocable {
            flags.push("model-only".to_owned());
        }
        if !skill.bundled_files.is_empty() {
            flags.push(format!("{} file(s)", skill.bundled_files.len()));
        }
        let flag_str = if flags.is_empty() {
            String::new()
        } else {
            format!(" ({})", flags.join(", "))
        };
        let _ = writeln!(
            out,
            "  - {:<24} [{}]{flag_str}\n    {}",
            skill.name,
            skill.scope.label(),
            skill.description
        );
    }
    out.push_str(
        "Tip: invoke via /<skill-name> [args] (or /skill:<name>), inspect with /skills show <name>, or rescan with /skills reload.",
    );
    out
}

/// 格式化单个 Skill 的完整元数据、附带文件与正文预览（供 `/skills show` 与 `medal skills show` 共用）。
pub fn format_skill_detail(
    skills: &[crate::skills::Skill],
    name: &str,
) -> Result<String, CliError> {
    let raw_query = name.trim().trim_start_matches('/');
    let stripped_query = raw_query
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("skill:"))
        .map_or(raw_query, |_| &raw_query[6..]);
    let Some(skill) = skills
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(raw_query))
        .or_else(|| {
            skills
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(stripped_query))
        })
    else {
        return Err(CliError::Config(format!(
            "skill '{stripped_query}' not found; run /skills to list discovered skills"
        )));
    };

    let mut out = format!("Skill: {}\n", skill.name);
    let _ = writeln!(out, "  Scope:          {}", skill.scope.label());
    if skill.builtin_content.is_some() {
        let _ = writeln!(out, "  Source:         built-in (embedded)");
    } else {
        let _ = writeln!(out, "  Directory:      {}", skill.dir.display());
        let _ = writeln!(out, "  SKILL.md:       {}", skill.path.display());
    }
    let _ = writeln!(
        out,
        "  Visibility:     model={}, user={}",
        !skill.disable_model_invocation, skill.user_invocable
    );
    let _ = writeln!(
        out,
        "  Size:           {} bytes (~{} catalog tokens){}",
        skill.bytes,
        skill.estimated_tokens,
        if skill.truncated { " [truncated]" } else { "" }
    );
    if let Some(hint) = &skill.argument_hint {
        let _ = writeln!(out, "  Argument hint:  {hint}");
    }
    if let Some(license) = &skill.license {
        let _ = writeln!(out, "  License:        {license}");
    }
    if let Some(compat) = &skill.compatibility {
        let _ = writeln!(out, "  Compatibility:  {compat}");
    }
    if skill.model.is_some() || skill.effort.is_some() || skill.mode.is_some() {
        let _ = writeln!(
            out,
            "  Overrides:      model={:?}, effort={:?}, mode={:?}",
            skill.model, skill.effort, skill.mode
        );
    }
    if !skill.shadowed_paths.is_empty() {
        out.push_str("  Shadowed:\n");
        for p in &skill.shadowed_paths {
            let _ = writeln!(out, "    - {}", p.display());
        }
    }
    if !skill.bundled_files.is_empty() {
        let _ = writeln!(out, "  Bundled files ({}):", skill.bundled_files.len());
        for rel in &skill.bundled_files {
            let _ = writeln!(out, "    - {rel}");
        }
    }
    let _ = writeln!(out, "\nDescription:\n  {}", skill.description);

    match crate::skills::read_skill_body(skill) {
        Ok((body, truncated)) => {
            let preview_lines: Vec<&str> = body.lines().take(24).collect();
            out.push_str("\nPreview (SKILL.md):\n");
            for line in &preview_lines {
                let _ = writeln!(out, "  {line}");
            }
            let total_lines = body.lines().count();
            if total_lines > preview_lines.len() || truncated {
                let _ = writeln!(
                    out,
                    "  ... ({total_lines} lines total; model loads full instructions via load_skill)"
                );
            }
        }
        Err(err) => {
            let _ = writeln!(out, "\nPreview unavailable: {err}");
        }
    }

    Ok(out.trim_end().to_owned())
}
