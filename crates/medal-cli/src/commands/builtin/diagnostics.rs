use crate::commands::CommandAction;
use crate::commands::CommandExecContext;
use crate::config::ResolvedConfig;
use crate::error::CliError;
use crate::render::CommandSink;
use crate::render::format_policy_mode;
use crate::wiring::build_policy_engine;
use medal_core::PolicyContext;
use medal_protocol::PolicyDecision;
use medal_protocol::TodoStatus;
use medal_tools::BackgroundJobSummary;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command as StdCommand;

pub(super) async fn handle_context_cmd<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    ctx.renderer.render_context_breakdown(&snap.context)
}

pub(super) async fn handle_cost_cmd<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    let u = snap.cumulative_usage;
    let total_in = u.total_input_tokens();
    let hit_pct = u
        .cache_read_tokens
        .saturating_mul(100)
        .checked_div(total_in)
        .unwrap_or(0);
    let cost_line = ctx.renderer.pricing().map_or_else(
        || "estimated cost: (pricing unavailable for this model)".to_owned(),
        |p| {
            format!(
                "estimated cost at current model rates: ~${:.4}",
                p.estimate_cost_usd(u)
            )
        },
    );
    let mut out = String::new();
    let _ = writeln!(out, "Model: {} | {cost_line}", snap.model);
    let _ = writeln!(
        out,
        "Input: {} uncached + {} cache_read + {} cache_write = {} total ({hit_pct}% cache hit)",
        u.input_tokens, u.cache_read_tokens, u.cache_write_tokens, total_in
    );
    let _ = write!(
        out,
        "Output: {} tokens | Session total: {} tokens",
        u.output_tokens,
        u.total_tokens()
    );
    ctx.renderer.write_plain(&out)?;
    Ok(())
}

pub(super) async fn handle_status_cmd<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    let usage = snap.cumulative_usage;
    let cost_str = ctx.renderer.pricing().map_or_else(String::new, |p| {
        format!(
            " | ~${:.4} at current model rates",
            p.estimate_cost_usd(usage)
        )
    });
    let branch_part = current_git_branch_async(ctx.cfg.workspace_root.clone())
        .await
        .map_or_else(String::new, |b| format!(" | git={b}"));
    let title_part = snap
        .title
        .as_deref()
        .map_or_else(String::new, |t| format!(" | title=\"{t}\""));
    let todo_part = if snap.todos.is_empty() {
        String::new()
    } else {
        let done = snap
            .todos
            .iter()
            .filter(|t| t.status == TodoStatus::Completed)
            .count();
        format!(" | todos={done}/{}", snap.todos.len())
    };
    ctx.renderer.write_notice(&format!(
        "session={} | head={:?} | model={} ({:?}) | mode={} | sandbox={} | ctx={}% | total_tokens={}{cost_str}{todo_part}{branch_part}{title_part}",
        ctx.session_id,
        snap.head_entry_id,
        snap.model,
        ctx.cfg.catalog_entry.protocol,
        format_policy_mode(snap.policy_mode),
        ctx.cfg.sandbox_enabled,
        snap.context.utilization_percent,
        usage.total_tokens()
    ))
}

pub(super) async fn handle_todos_cmd<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    if snap.todos.is_empty() {
        ctx.renderer
            .write_notice("no tasks in active branch checklist")?;
        return Ok(());
    }
    let done = snap
        .todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    let mut out = format!("Active tasks ({done}/{} completed):\n", snap.todos.len());
    for item in &snap.todos {
        let icon = match item.status {
            TodoStatus::Completed => "[x]",
            TodoStatus::InProgress => "[>]",
            TodoStatus::Pending => "[ ]",
            TodoStatus::Cancelled => "[-]",
        };
        let _ = writeln!(out, "  {icon} ({}) {}", item.id, item.content);
    }
    ctx.renderer.write_plain(out.trim_end())
}

pub(super) async fn handle_bg_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    if let Some(raw) = arg {
        let tokens: Vec<&str> = raw.split_whitespace().collect();
        match tokens.as_slice() {
            ["list"] => {}
            ["stop-all" | "stop"] | ["stop", "all"] => {
                let active_before = ctx.bg_shells.running_count().await;
                ctx.bg_shells.stop_all().await;
                if active_before == 0 {
                    ctx.renderer
                        .write_notice("no running background shell jobs to stop")?;
                } else {
                    ctx.renderer.write_notice(&format!(
                        "stopped {active_before} running background shell job(s)"
                    ))?;
                }
                return Ok(());
            }
            ["stop", id] => {
                return Err(CliError::Parse(format!(
                    "stopping single job '{id}' from /bg is not supported directly; use '/bg stop-all' or ask the agent to run shell_bg_stop"
                )));
            }
            _ => {
                return Err(CliError::Parse("usage: /bg [list | stop-all]".to_owned()));
            }
        }
    }

    let summaries = ctx.bg_shells.list_summaries().await;
    if summaries.is_empty() {
        ctx.renderer
            .write_notice("no background shell jobs in this session")?;
        return Ok(());
    }
    ctx.renderer.write_plain(&format_bg_jobs_report(&summaries))
}

fn format_bg_jobs_report(summaries: &[BackgroundJobSummary]) -> String {
    let running = summaries.iter().filter(|j| j.running).count();
    let mut out = format!(
        "Background shell jobs ({} total, {running} active):\n",
        summaries.len()
    );
    for job in summaries {
        let marker = if job.running { "*" } else { " " };
        let _ = writeln!(
            out,
            "  {marker} {} [{}] ({}ms, cwd={}): {}",
            job.id, job.status, job.elapsed_ms, job.cwd, job.command
        );
    }
    if running > 0 {
        out.push_str("Tip: run '/bg stop-all' to terminate all running background jobs.");
    }
    out.trim_end().to_owned()
}

pub(super) async fn handle_tools_cmd<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    let mut engine = build_policy_engine(ctx.cfg);
    engine.set_mode(snap.policy_mode);
    for approved in &snap.session_approved_tools {
        engine.approve_for_session(approved);
    }

    let mut out = format!(
        "Registered tools ({} total, mode={}):\n",
        snap.tools.len(),
        format_policy_mode(snap.policy_mode)
    );
    let empty_input = serde_json::json!({});
    for spec in &snap.tools {
        let eval = engine.evaluate(&PolicyContext {
            session_id: snap.session_id,
            workspace_root: &ctx.cfg.workspace_root,
            spec,
            input: &empty_input,
            is_subagent: false,
            sandbox_enabled: ctx.cfg.sandbox_enabled,
        });
        let verdict = match eval.decision {
            PolicyDecision::Allow => "allow",
            PolicyDecision::Ask { .. } => "ask",
            PolicyDecision::Deny { .. } => "deny",
        };
        let scoped_suffix = snap
            .session_approved_patterns
            .get(&spec.name)
            .filter(|pats| !pats.is_empty())
            .map(|pats| {
                let joined: Vec<&str> = pats.iter().map(String::as_str).collect();
                format!(" [session patterns: {}]", joined.join(", "))
            })
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  - {:<16} {:<12} {:<18} policy={} ({}){scoped_suffix}",
            spec.name,
            format!("{:?}", spec.capability),
            format!("{:?}", spec.concurrency),
            verdict,
            eval.matched_policy
        );
    }
    ctx.renderer.write_plain(out.trim_end())?;
    Ok(())
}

pub(super) async fn handle_doctor_slash_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    match arg.map(str::to_ascii_lowercase).as_deref() {
        Some("fix") => Ok(CommandAction::OpenDoctor { auto_fix: true }),
        None | Some("report") => {
            let report =
                collect_doctor_report_async(ctx.cfg, ctx.registry.custom_command_count()).await;
            ctx.renderer.write_plain(&report)?;
            Ok(CommandAction::Continue)
        }
        Some(other) => Err(CliError::Parse(format!(
            "unknown /doctor subcommand '{other}'; expected report or fix"
        ))),
    }
}

/// 生成本地环境与配置健康诊断报告（供 `/doctor` 与 `medal doctor` 共用）。
pub fn collect_doctor_report(cfg: &ResolvedConfig, custom_command_count: usize) -> String {
    let auth_path = crate::auth::default_auth_path(&cfg.medal_home);
    let global_cfg_path = crate::config::default_global_config_path();
    let checks = crate::doctor::collect_diagnostics(
        cfg,
        &auth_path,
        &global_cfg_path,
        custom_command_count,
        &[],
    );
    crate::doctor::format_diagnostics_report(&checks)
}

/// 在后台阻塞线程池中异步生成本地环境与配置健康诊断报告（避免阻塞 Tokio 运行时）。
pub async fn collect_doctor_report_async(
    cfg: &ResolvedConfig,
    custom_command_count: usize,
) -> String {
    let auth_path = crate::auth::default_auth_path(&cfg.medal_home);
    let global_cfg_path = crate::config::default_global_config_path();
    let checks = crate::doctor::collect_diagnostics_async(
        cfg.clone(),
        auth_path,
        global_cfg_path,
        custom_command_count,
        Vec::new(),
    )
    .await;
    crate::doctor::format_diagnostics_report(&checks)
}

pub(crate) fn current_git_branch(workspace_root: &Path) -> Option<String> {
    let out = StdCommand::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(workspace_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!branch.is_empty()).then_some(branch)
}

/// 在后台阻塞线程池中异步探测当前 Git 分支，避免同步子进程阻塞 TUI/Tokio 事件循环。
pub(crate) async fn current_git_branch_async(workspace_root: PathBuf) -> Option<String> {
    tokio::task::spawn_blocking(move || current_git_branch(&workspace_root))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn format_bg_jobs_report_shows_active_and_completed_jobs() {
        let summaries = vec![
            BackgroundJobSummary {
                id: "bg_1".to_owned(),
                command: "cargo watch".to_owned(),
                cwd: ".".to_owned(),
                status: "running".to_owned(),
                running: true,
                elapsed_ms: 1500,
            },
            BackgroundJobSummary {
                id: "bg_2".to_owned(),
                command: "echo done".to_owned(),
                cwd: ".".to_owned(),
                status: "exited(0)".to_owned(),
                running: false,
                elapsed_ms: 42,
            },
        ];
        let text = format_bg_jobs_report(&summaries);
        assert!(text.contains("2 total, 1 active"), "{text}");
        assert!(
            text.contains("* bg_1 [running] (1500ms, cwd=.): cargo watch"),
            "{text}"
        );
        assert!(
            text.contains("  bg_2 [exited(0)] (42ms, cwd=.): echo done"),
            "{text}"
        );
        assert!(text.contains("/bg stop-all"), "{text}");
    }
}
