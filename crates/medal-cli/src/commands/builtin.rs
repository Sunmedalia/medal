//! 25 个对标 Claude Code & Codex CLI 的内建斜杠命令实现及共享诊断/审查助手。

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;

use medal_core::{PolicyAction, PolicyContext, PolicyRule, SessionState, SessionStore};
use medal_protocol::{
    AgentEvent, CapabilityKind, ContentBlock, EntryId, EntryPayload, PolicyDecision, PolicyMode,
    SessionEntry, TodoStatus, ToolOutputBlock,
};
use medal_store::JsonlSessionStore;
use medal_tools::BackgroundJobSummary;
use tokio::sync::mpsc;

use crate::commands::{
    ArgCompleterKind, CommandAction, CommandCategory, CommandExecContext, CommandMeta,
};
use crate::config::{ResolvedConfig, parse_policy_mode, parse_thinking_spec};
use crate::error::CliError;
use crate::render::{CommandSink, format_policy_mode};
use crate::wiring::{build_policy_engine, resolve_entry_id_prefix, resolve_session_id_prefix};

const MAX_DIFF_PREVIEW_LINES: usize = 200;
const MAX_REVIEW_DIFF_CHARS: usize = 48_000;
const MAX_REVIEW_UNTRACKED_FILE_BYTES: usize = 32 * 1024;
const MAX_REVIEW_UNTRACKED_TOTAL_BYTES: usize = 128 * 1024;
const MAX_REVIEW_UNTRACKED_FILES: usize = 100;
const MAX_REVIEW_SKIPPED_NOTICES: usize = 20;
const REVIEW_EXCLUDED_LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "poetry.lock",
    "uv.lock",
    "go.sum",
    "Gemfile.lock",
    "composer.lock",
    "Podfile.lock",
    "bun.lockb",
    "bun.lock",
    "flake.lock",
];

/// 返回全部内建斜杠命令元信息定义（顺序无影响，注册表按字典序存储）。
#[allow(clippy::too_many_lines)]
pub fn builtin_command_metas() -> Vec<CommandMeta> {
    vec![
        meta(
            "new",
            &["clear"],
            CommandCategory::Session,
            Some("[model]"),
            "Start a fresh session (optionally switching model)",
            "Usage: /new [model_id]\nStarts a brand-new session with an empty conversation history.",
            ArgCompleterKind::ModelId,
        ),
        meta(
            "resume",
            &["r"],
            CommandCategory::Session,
            Some("<session_id|prefix|last>"),
            "Switch to a saved historical session",
            "Usage: /resume <session_id|prefix|last>\nResumes an existing persisted session from disk.",
            ArgCompleterKind::SessionId,
        ),
        meta(
            "sessions",
            &["history"],
            CommandCategory::Session,
            Some("[all | show <id> | delete <id>]"),
            "List, inspect, or delete saved sessions",
            "Usage: /sessions [all | <limit> | show <id|prefix> | delete <id|prefix>]\nLists recent sessions or inspects/deletes a persisted session.",
            ArgCompleterKind::SessionsAction,
        ),
        meta(
            "fork",
            &[],
            CommandCategory::Session,
            Some("<entry_id|prefix>"),
            "Fork active branch to a historical DAG entry",
            "Usage: /fork [entry_id|prefix]\nMoves the active HEAD pointer to an earlier entry without losing history.",
            ArgCompleterKind::None,
        ),
        meta(
            "rewind",
            &["undo"],
            CommandCategory::Session,
            Some("[turn_number | last]"),
            "Rewind conversation back to before a user turn",
            "Usage: /rewind [list | last | <turn_number>]\nLists user turns or non-destructively rewinds HEAD before a turn.",
            ArgCompleterKind::None,
        ),
        meta(
            "rename",
            &[],
            CommandCategory::Session,
            Some("<title>"),
            "Set or update the human-readable session title",
            "Usage: /rename <title>\nPersists a SessionRenamed entry for easier identification in /sessions.",
            ArgCompleterKind::None,
        ),
        meta(
            "export",
            &[],
            CommandCategory::Session,
            Some("[path] [--json]"),
            "Export active session transcript to Markdown or JSON",
            "Usage: /export [path] [--json]\nExports the active conversation branch to a Markdown or JSON file.",
            ArgCompleterKind::FilePath,
        ),
        meta(
            "model",
            &["m"],
            CommandCategory::ModelAndMode,
            Some("[model_id | provider/model]"),
            "Inspect or hot-swap the active LLM model",
            "Usage: /model [model_id | provider/model]\nShows current model or switches model live when idle.",
            ArgCompleterKind::ModelId,
        ),
        meta(
            "models",
            &[],
            CommandCategory::ModelAndMode,
            Some("[list [provider] | show <id> | sync]"),
            "List, inspect, or sync models.dev catalog",
            "Usage: /models [list [provider] | show <model_id> | sync]\nLists available models, shows details, or syncs models.dev into local cache.",
            ArgCompleterKind::ModelsAction,
        ),
        meta(
            "login",
            &["auth", "key", "keys"],
            CommandCategory::ModelAndMode,
            Some("[provider]"),
            "Connect a provider or custom gateway",
            "Usage: /login [provider|custom]\nFor a custom gateway, enter URL and API key. Save to fetch models, or specify a model ID if listing is unavailable.",
            ArgCompleterKind::ProviderId,
        ),
        meta(
            "logout",
            &[],
            CommandCategory::ModelAndMode,
            Some("[provider]"),
            "Remove saved credentials from ~/.medal/auth.json",
            "Usage: /logout [provider]\nRemoves a saved API key from ~/.medal/auth.json and reloads provider.",
            ArgCompleterKind::ProviderId,
        ),
        meta(
            "effort",
            &["thinking"],
            CommandCategory::ModelAndMode,
            Some("[low|med|high|xhigh|max|off]"),
            "Inspect or update reasoning/thinking effort",
            "Usage: /effort [low|medium|high|xhigh|max|off]\nDynamically adjusts thinking effort for subsequent model steps.",
            ArgCompleterKind::Effort,
        ),
        meta(
            "mode",
            &[],
            CommandCategory::ModelAndMode,
            Some("[standard|plan|auto-edit|...]"),
            "Inspect or switch the active permission policy mode",
            "Usage: /mode [standard|plan|auto-edit|bypass-approvals|dangerously-bypass-all]",
            ArgCompleterKind::PolicyMode,
        ),
        meta(
            "plan",
            &[],
            CommandCategory::ModelAndMode,
            Some("[off | <task>]"),
            "Toggle read-only Plan mode or submit a planning task",
            "Usage: /plan [off | <task>]\nToggles strict read-only Plan mode; optionally submits a planning prompt.",
            ArgCompleterKind::PlanArg,
        ),
        meta(
            "permissions",
            &["perms"],
            CommandCategory::ModelAndMode,
            Some("[list | add <allow|ask|deny> <cap> [pat] | remove <idx|id> | reset]"),
            "Inspect, add, remove, or reset permission policy rules",
            "Usage: /permissions [list | add <allow|ask|deny> <capability> [pattern] | remove <index|id> | reset]\nShows mode, configured rules, and session approvals; add/remove persists rules to config.toml and updates the live engine.",
            ArgCompleterKind::PermissionsAction,
        ),
        meta(
            "compact",
            &[],
            CommandCategory::ContextAndCost,
            Some("[focus instructions]"),
            "Compact active branch into a cache-stable checkpoint",
            "Usage: /compact [focus]\nSummarizes prior turns into a CompactionCheckpoint (supports Ctrl-C cancel).",
            ArgCompleterKind::None,
        ),
        meta(
            "context",
            &["ctx"],
            CommandCategory::ContextAndCost,
            None,
            "Inspect itemized context window usage breakdown",
            "Usage: /context\nDisplays system prompt, tools, summary, and message token breakdown.",
            ArgCompleterKind::None,
        ),
        meta(
            "cost",
            &["usage"],
            CommandCategory::ContextAndCost,
            None,
            "Show session token breakdown and estimated USD cost",
            "Usage: /cost\nDisplays input, cache read/write, output tokens, and estimated USD cost.",
            ArgCompleterKind::None,
        ),
        meta(
            "status",
            &[],
            CommandCategory::ContextAndCost,
            None,
            "Show session, model, mode, git branch, and token summary",
            "Usage: /status\nDisplays a compact status summary of the active runtime session.",
            ArgCompleterKind::None,
        ),
        meta(
            "todos",
            &["todo"],
            CommandCategory::Workflow,
            None,
            "Show active branch structured task checklist",
            "Usage: /todos\nDisplays the structured task checklist maintained by todo_write on the active branch.",
            ArgCompleterKind::None,
        ),
        meta(
            "bg",
            &["jobs"],
            CommandCategory::Workflow,
            Some("[list | stop-all]"),
            "List or stop background shell jobs",
            "Usage: /bg [list | stop-all]\nShows active and recent background shell jobs in this session, or stops all running jobs.",
            ArgCompleterKind::None,
        ),
        meta(
            "diff",
            &[],
            CommandCategory::Workflow,
            Some("[--stat | --staged | --name-only | <ref>]"),
            "Preview git status and working tree diff (0 tokens)",
            "Usage: /diff [--stat|--shortstat|--numstat|--name-only|--name-status|--staged|--cached|--summary|--word-diff|-U<N>] [<ref>] [-- <path>...]\nShows git status and diff locally without calling the model.",
            ArgCompleterKind::FilePath,
        ),
        meta(
            "review",
            &[],
            CommandCategory::Workflow,
            Some("[--base <ref> | --commit <sha>]"),
            "Run structured read-only code review over git changes",
            "Usage: /review [--uncommitted | --base <ref> | --commit <sha>] [instructions]\nCollects git changes and submits a review prompt in Plan mode.",
            ArgCompleterKind::ReviewFlag,
        ),
        meta(
            "init",
            &[],
            CommandCategory::Workflow,
            Some("[AGENTS.md | MEDAL.md]"),
            "Generate project instruction file for the workspace",
            "Usage: /init [AGENTS.md | MEDAL.md]\nAsks the agent to inspect the repository and write concise project instructions.",
            ArgCompleterKind::None,
        ),
        meta(
            "memory",
            &[],
            CommandCategory::Workflow,
            Some("[list | reload]"),
            "Inspect or reload discovered MEDAL/AGENTS/CLAUDE memory files",
            "Usage: /memory [list | reload]\nLists discovered instruction files and token counts, or reloads from disk.",
            ArgCompleterKind::MemoryAction,
        ),
        meta(
            "paste-image",
            &["paste_image"],
            CommandCategory::Workflow,
            Some("[prompt]"),
            "Attach a screenshot from system clipboard and send to model",
            "Usage: /paste-image [prompt]\nCaptures PNG/JPEG image from macOS/Linux clipboard and submits a multimodal prompt.",
            ArgCompleterKind::None,
        ),
        meta(
            "tools",
            &[],
            CommandCategory::Diagnostics,
            None,
            "List registered tools and current policy decisions",
            "Usage: /tools\nLists every registered tool, its capability/concurrency, and live policy verdict.",
            ArgCompleterKind::None,
        ),
        meta(
            "settings",
            &["prefs"],
            CommandCategory::Diagnostics,
            None,
            "Open interactive settings editor and save to config.toml",
            "Usage: /settings\nOpens the interactive configuration panel for model, effort, policy, sandbox, and defaults.",
            ArgCompleterKind::None,
        ),
        meta(
            "fullscreen",
            &["fs"],
            CommandCategory::Diagnostics,
            Some("[toggle | on | off]"),
            "Toggle interactive full-screen workspace with scrollable transcript",
            "Usage: /fullscreen [toggle | on | off]\nSwitches between Inline scrollback viewport and Alternate Screen workspace (aliases: /fs).",
            ArgCompleterKind::FullscreenArg,
        ),
        meta(
            "statusbar",
            &["statusline", "footer"],
            CommandCategory::Diagnostics,
            Some("[edit | balanced | rich | minimal | compact | reset]"),
            "Customize bottom status bar layout, modules, and graphical charts",
            "Usage: /statusbar [edit | balanced | rich | minimal | compact | reset]\nOpens live-preview customizer or applies a named status bar preset with bar/ring/dot gauges.",
            ArgCompleterKind::StatusBarArg,
        ),
        meta(
            "config",
            &[],
            CommandCategory::Diagnostics,
            Some("[show | path | edit | reload]"),
            "Inspect, edit, or reload configuration and paths",
            "Usage: /config [show | path | edit | reload]\nShows effective config, file paths, opens /settings, or reloads config/auth from disk.",
            ArgCompleterKind::ConfigAction,
        ),
        meta(
            "doctor",
            &[],
            CommandCategory::Diagnostics,
            Some("[report | fix]"),
            "Diagnose & repair config, keys, cache, sandbox, and logs",
            "Usage: /doctor [report | fix]\nOpens interactive diagnostics & one-key repair panel in TUI, or prints/repairs in CLI.",
            ArgCompleterKind::DoctorAction,
        ),
        meta(
            "help",
            &["?"],
            CommandCategory::Diagnostics,
            Some("[command]"),
            "List slash commands or show detailed usage for one",
            "Usage: /help [command]\nLists all built-in/custom commands, shortcuts (@file, !cmd), or details for one command.",
            ArgCompleterKind::CommandName,
        ),
        meta(
            "exit",
            &["quit", "q"],
            CommandCategory::Diagnostics,
            None,
            "Save history and exit the interactive REPL",
            "Usage: /exit\nGracefully shuts down the session runtime and exits.",
            ArgCompleterKind::None,
        ),
    ]
}

fn meta(
    name: &str,
    aliases: &[&str],
    category: CommandCategory,
    arg_hint: Option<&str>,
    summary: &str,
    usage: &str,
    completer: ArgCompleterKind,
) -> CommandMeta {
    CommandMeta {
        name: name.to_owned(),
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        category,
        arg_hint: arg_hint.map(str::to_owned),
        summary: summary.to_owned(),
        usage: usage.to_owned(),
        completer,
    }
}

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
        "resume" => handle_resume_cmd(trimmed_opt.as_deref(), ctx).await,
        "sessions" => {
            handle_sessions_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "fork" => {
            handle_fork_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "rewind" => {
            handle_rewind_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "rename" => {
            handle_rename_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "export" => {
            handle_export_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "model" => handle_model_cmd(trimmed_opt.as_deref(), ctx).await,
        "models" => handle_models_slash_cmd(trimmed_opt.as_deref(), ctx),
        "login" => Ok(CommandAction::OpenAuth {
            provider_id: trimmed_opt,
        }),
        "logout" => Ok(CommandAction::LogoutProvider {
            provider_id: trimmed_opt,
        }),
        "settings" => Ok(CommandAction::OpenSettings),
        "fullscreen" => handle_fullscreen_cmd(trimmed_opt.as_deref()),
        "statusbar" => handle_statusbar_cmd(trimmed_opt.as_deref(), ctx),
        "effort" => {
            handle_effort_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "mode" => {
            handle_mode_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "plan" => handle_plan_cmd(trimmed_opt.as_deref(), ctx).await,
        "permissions" => handle_permissions_cmd(trimmed_opt.as_deref(), ctx).await,
        "compact" => {
            handle_compact_cmd(trimmed_opt, ctx).await?;
            Ok(CommandAction::Continue)
        }
        "context" => {
            handle_context_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "cost" => {
            handle_cost_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "status" => {
            handle_status_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "todos" => {
            handle_todos_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "bg" => {
            handle_bg_cmd(trimmed_opt.as_deref(), ctx).await?;
            Ok(CommandAction::Continue)
        }
        "diff" => {
            handle_diff_cmd(trimmed_opt.as_deref(), ctx)?;
            Ok(CommandAction::Continue)
        }
        "review" => handle_review_cmd(args, ctx).await,
        "init" => Ok(handle_init_cmd(trimmed_opt.as_deref(), ctx)),
        "memory" => handle_memory_cmd(trimmed_opt.as_deref(), ctx),
        "paste-image" => {
            ctx.renderer.write_notice(
                "/paste-image attaches clipboard screenshots directly in interactive TUI; in REPL you can also reference local images via @screenshot.png",
            )?;
            Ok(CommandAction::Continue)
        }
        "tools" => {
            handle_tools_cmd(ctx).await?;
            Ok(CommandAction::Continue)
        }
        "config" => handle_config_slash_cmd(trimmed_opt.as_deref(), ctx),
        "doctor" => handle_doctor_slash_cmd(trimmed_opt.as_deref(), ctx).await,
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

async fn handle_resume_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if ctx.cfg.ephemeral {
        ctx.renderer
            .write_notice("cannot resume disk sessions in --ephemeral mode")?;
        return Ok(CommandAction::Continue);
    }
    let store = JsonlSessionStore::new(&ctx.cfg.session_dir);
    let metas = store.list_sessions().await?;
    let Some(query) = arg else {
        if metas.is_empty() {
            ctx.renderer.write_notice("no saved sessions found")?;
        } else {
            ctx.renderer
                .write_notice("usage: /resume <session_id|prefix|last> (recent sessions below):")?;
            for m in metas.iter().take(8) {
                let title = m.title.as_deref().unwrap_or("(untitled)");
                ctx.renderer
                    .write_plain(&format!("  {} | {} | {}", m.id, m.model, title))?;
            }
        }
        return Ok(CommandAction::Continue);
    };

    let target = if query.eq_ignore_ascii_case("last") {
        let ws_str = ctx.cfg.workspace_root.display().to_string();
        metas
            .iter()
            .find(|m| {
                m.id != ctx.session_id && m.workspace_root.as_deref() == Some(ws_str.as_str())
            })
            .map(|m| m.id)
            .ok_or_else(|| CliError::Config("no saved sessions found to resume".to_owned()))?
    } else {
        resolve_session_id_prefix(&metas, query)?
    };

    Ok(CommandAction::SwitchSession {
        session_id: target,
        fork_entry: None,
    })
}

async fn handle_sessions_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let store = JsonlSessionStore::new(&ctx.cfg.session_dir);
    let metas = store.list_sessions().await?;

    if let Some(raw) = arg {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("");
        let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());
        if sub.eq_ignore_ascii_case("show") {
            let query = rest.ok_or_else(|| {
                CliError::Parse("usage: /sessions show <session_id|prefix>".to_owned())
            })?;
            let sid = resolve_session_id_prefix(&metas, query)?;
            let entries = store.load_entries(&sid).await?;
            let state = SessionState::from_entries(sid, entries)?;
            let branch = state.active_branch()?;
            let mut out = format!(
                "Session: {sid} | model={} | title={:?} | active_entries={}\n",
                state.model().unwrap_or("-"),
                state.title().unwrap_or("(untitled)"),
                branch.len()
            );
            for (idx, entry) in branch.iter().take(40).enumerate() {
                let _ = writeln!(
                    out,
                    "  [{idx:>3}] {}  {}",
                    entry.id,
                    crate::summarize_entry(&entry.payload)
                );
            }
            if branch.len() > 40 {
                let _ = writeln!(out, "  ... ({} total entries)", branch.len());
            }
            ctx.renderer.write_plain(out.trim_end())?;
            return Ok(());
        }
        if sub.eq_ignore_ascii_case("delete") {
            if ctx.cfg.ephemeral {
                return Err(CliError::Config(
                    "cannot delete disk sessions in --ephemeral mode".to_owned(),
                ));
            }
            let query = rest.ok_or_else(|| {
                CliError::Parse("usage: /sessions delete <session_id|prefix>".to_owned())
            })?;
            let sid = resolve_session_id_prefix(&metas, query)?;
            if sid == ctx.session_id {
                return Err(CliError::Config(
                    "cannot delete the active session; switch with /new or /resume first"
                        .to_owned(),
                ));
            }
            let path = ctx.cfg.session_dir.join(format!("{sid}.jsonl"));
            std::fs::remove_file(&path)?;
            ctx.renderer
                .write_notice(&format!("deleted session {sid}"))?;
            return Ok(());
        }
    }

    if metas.is_empty() {
        ctx.renderer.write_notice("no saved sessions found")?;
        return Ok(());
    }

    let (show_all, limit) = match arg {
        Some(a) if a.eq_ignore_ascii_case("all") => (true, 25),
        Some(a) => (true, a.parse::<usize>().unwrap_or(10).clamp(1, 100)),
        None => (false, 10),
    };

    let ws_str = ctx.cfg.workspace_root.display().to_string();
    let filtered: Vec<_> = metas
        .into_iter()
        .filter(|m| {
            show_all
                || m.workspace_root.is_none()
                || m.workspace_root.as_deref() == Some(ws_str.as_str())
        })
        .take(limit)
        .collect();

    if filtered.is_empty() {
        ctx.renderer
            .write_notice("no sessions in this workspace (try /sessions all)")?;
        return Ok(());
    }

    for m in filtered {
        let marker = if m.id == ctx.session_id { "*" } else { " " };
        let title = m.title.as_deref().unwrap_or("(untitled)");
        ctx.renderer.write_notice(&format!(
            "{marker}{} | {} | entries={} | {}",
            m.id, m.model, m.entry_count, title
        ))?;
    }
    Ok(())
}

// 直接从活跃运行时读取当前分支条目，同时兼容持久化会话与 `--ephemeral` 内存会话，且始终与运行时 HEAD 对齐。
async fn active_session_state<S: CommandSink>(
    ctx: &CommandExecContext<'_, S>,
) -> Result<SessionState, CliError> {
    let entries = ctx.handle.active_branch().await?;
    Ok(SessionState::from_entries(ctx.session_id, entries)?)
}

async fn handle_fork_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(query) = arg else {
        let snap = ctx.handle.snapshot().await?;
        ctx.renderer
            .write_notice("usage: /fork <entry_id|prefix> (recent turn entries):")?;
        for rp in snap.rewind_points.iter().rev().take(6) {
            ctx.renderer.write_plain(&format!(
                "  turn {:>2} | {} | {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(());
    };

    let target_entry: EntryId = if let Ok(exact) = query.parse::<EntryId>() {
        exact
    } else {
        let state = active_session_state(ctx).await?;
        let branch = state.active_branch()?;
        resolve_entry_id_prefix(&branch, query)?
    };

    ctx.handle.fork(target_entry).await?;
    if let Some(head) = drain_local_ack(ctx.events, ctx.renderer, |evt| match evt {
        AgentEvent::SessionForked { new_head_id, .. } => Some(*new_head_id),
        _ => None,
    })
    .await?
    {
        *ctx.head_entry_id = Some(head);
        ctx.file_tracker.clear();
    }
    Ok(())
}

async fn handle_rewind_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    if snap.rewind_points.is_empty() {
        ctx.renderer
            .write_notice("no user turns in active branch to rewind")?;
        return Ok(());
    }

    let Some(sub) = arg else {
        ctx.renderer
            .write_notice("Rewind points (use /rewind <turn> or /rewind last):")?;
        for rp in &snap.rewind_points {
            ctx.renderer.write_plain(&format!(
                "  [{:>2}] {}  {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(());
    };

    if sub.eq_ignore_ascii_case("list") {
        for rp in &snap.rewind_points {
            ctx.renderer.write_plain(&format!(
                "  [{:>2}] {}  {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(());
    }

    let chosen = if sub.eq_ignore_ascii_case("last") {
        snap.rewind_points.last()
    } else {
        let turn_num = sub
            .parse::<usize>()
            .map_err(|_| CliError::Parse(format!("invalid rewind target '{sub}'")))?;
        snap.rewind_points
            .iter()
            .find(|rp| rp.turn_index == turn_num)
    };

    let Some(point) = chosen else {
        ctx.renderer
            .write_notice(&format!("rewind target '{sub}' not found"))?;
        return Ok(());
    };

    let Some(parent_id) = point.parent_entry_id else {
        ctx.renderer
            .write_notice("cannot rewind past session root; use /new to start fresh")?;
        return Ok(());
    };

    ctx.handle.fork(parent_id).await?;
    if let Some(new_head) = drain_local_ack(ctx.events, ctx.renderer, |evt| match evt {
        AgentEvent::SessionForked { new_head_id, .. } => Some(*new_head_id),
        _ => None,
    })
    .await?
    {
        *ctx.head_entry_id = Some(new_head);
        ctx.file_tracker.clear();
        ctx.renderer.write_notice(&format!(
            "rewound before turn {} ('{}') -> head {new_head} (note: workspace files on disk are unchanged)",
            point.turn_index, point.preview
        ))?;
    }
    Ok(())
}

async fn handle_rename_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(title) = arg else {
        let snap = ctx.handle.snapshot().await?;
        let current = snap.title.as_deref().unwrap_or("(untitled)");
        ctx.renderer.write_notice(&format!(
            "current title: {current} | usage: /rename <title>"
        ))?;
        return Ok(());
    };
    ctx.handle.rename_session(title).await?;
    let _ = drain_local_ack(ctx.events, ctx.renderer, |evt| match evt {
        AgentEvent::SessionRenamed { .. } => Some(()),
        _ => None,
    })
    .await?;
    Ok(())
}

async fn handle_export_cmd<S: CommandSink>(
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

/// 将活跃分支条目格式化为 Markdown 或 JSON 导出字符串（与 `medal sessions export` 共用）。
pub fn render_export_content(
    state: &SessionState,
    branch: &[&SessionEntry],
    as_json: bool,
) -> Result<String, CliError> {
    if as_json {
        return serde_json::to_string_pretty(branch)
            .map_err(|err| CliError::Parse(format!("failed to serialize session export: {err}")));
    }

    let mut md = String::new();
    let title = state.title().unwrap_or("medal session");
    let _ = writeln!(md, "# {title}\n");
    let _ = writeln!(md, "- **Session ID**: `{}`", state.session_id());
    let _ = writeln!(md, "- **Model**: `{}`", state.model().unwrap_or("unknown"));
    if let Some(ws) = state.workspace_root() {
        let _ = writeln!(md, "- **Workspace**: `{ws}`");
    }
    let _ = writeln!(md, "- **Active entries**: {}\n", branch.len());

    for entry in branch {
        match &entry.payload {
            EntryPayload::UserMessage { content } => {
                md.push_str("## User\n\n");
                append_blocks_markdown(&mut md, content);
            }
            EntryPayload::AssistantMessage { content, .. } => {
                md.push_str("## Assistant\n\n");
                append_blocks_markdown(&mut md, content);
            }
            EntryPayload::ToolResults { results, .. } if !results.is_empty() => {
                md.push_str("## Tool Results\n\n");
                append_tool_results_markdown(&mut md, results);
            }
            EntryPayload::CompactionCheckpoint { summary, .. } => {
                md.push_str("## Compaction Checkpoint\n\n");
                md.push_str(summary);
                md.push_str("\n\n");
            }
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            }
            | EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                ..
            } => {
                if let Some(pid) = provider {
                    let _ = writeln!(md, "> Model changed: `{previous}` -> `{pid}/{current}`\n");
                } else {
                    let _ = writeln!(md, "> Model changed: `{previous}` -> `{current}`\n");
                }
                if let EntryPayload::ModelAndPolicyChanged {
                    previous_mode,
                    current_mode,
                    ..
                } = &entry.payload
                {
                    let _ = writeln!(
                        md,
                        "> Mode changed: `{previous_mode:?}` -> `{current_mode:?}`\n"
                    );
                }
            }
            EntryPayload::PolicyModeChanged { previous, current } => {
                let _ = writeln!(md, "> Mode changed: `{previous:?}` -> `{current:?}`\n");
            }
            EntryPayload::SessionRenamed { title } => {
                let _ = writeln!(md, "> Session renamed to: `{title}`\n");
            }
            _ => {}
        }
    }
    Ok(md)
}

fn markdown_code_fence(text: &str) -> String {
    let mut max_run = 0usize;
    let mut current_run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            current_run += 1;
            max_run = max_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    "`".repeat(max_run.saturating_add(1).max(3))
}

fn append_blocks_markdown(out: &mut String, blocks: &[ContentBlock]) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                out.push_str(text);
                out.push_str("\n\n");
            }
            ContentBlock::Thinking { text, .. } if !text.trim().is_empty() => {
                out.push_str("<details><summary>Thinking</summary>\n\n");
                out.push_str(text);
                out.push_str("\n\n</details>\n\n");
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let _ = writeln!(out, "- Tool call `{name}` (`{id}`): `{input}`\n");
            }
            _ => {}
        }
    }
}

fn append_tool_results_markdown(out: &mut String, results: &[ContentBlock]) {
    for block in results {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        {
            let badge = if *is_error { " [ERROR]" } else { "" };
            let _ = writeln!(out, "### Tool Result `{tool_use_id}`{badge}\n");
            if content.is_empty() {
                out.push_str("_(empty output)_\n\n");
                continue;
            }
            for item in content {
                match item {
                    ToolOutputBlock::Text { text } => {
                        let body = text.trim_end_matches('\n');
                        let fence = markdown_code_fence(body);
                        let _ = writeln!(out, "{fence}text\n{body}\n{fence}\n");
                    }
                    ToolOutputBlock::TruncatedNotice {
                        original_bytes,
                        kept_bytes,
                        spill_path,
                    } => {
                        if let Some(path) = spill_path {
                            let _ = writeln!(
                                out,
                                "> Truncated: kept {kept_bytes} of {original_bytes} bytes (full output: `{path}`)\n"
                            );
                        } else {
                            let _ = writeln!(
                                out,
                                "> Truncated: kept {kept_bytes} of {original_bytes} bytes\n"
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_model_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let Some(spec) = arg else {
        let snap = ctx.handle.snapshot().await?;
        let effort = snap
            .thinking
            .effort
            .map_or_else(|| "off".to_owned(), |e| e.as_str().to_owned());
        let active_provider = &ctx.cfg.catalog_entry.provider_id;
        let auth_status = ctx.cfg.api_key_source.summary();
        ctx.renderer.write_notice(&format!(
            "active model: {active_provider}/{} ({:?}, {auth_status}, effort={effort})",
            snap.model, ctx.cfg.catalog_entry.protocol
        ))?;
        if ctx.ready_models.is_empty() {
            ctx.renderer.write_plain(
                "  no authenticated models available; set a provider API key or run `/login` in TUI",
            )?;
        } else {
            let active_qualified = format!("{active_provider}/{}", snap.model);
            let mut prioritized: Vec<&str> = Vec::new();
            for group in [0u8, 1, 2] {
                for spec_item in &ctx.ready_models {
                    let is_active = spec_item == &active_qualified || spec_item == &snap.model;
                    let is_core = matches!(
                        spec_item.split_once('/').map_or("", |(p, _)| p),
                        "anthropic" | "openai" | "deepseek"
                    );
                    let bucket = if is_active {
                        0
                    } else if is_core {
                        1
                    } else {
                        2
                    };
                    if bucket == group && prioritized.len() < 20 {
                        prioritized.push(spec_item.as_str());
                    }
                }
            }
            let suffix = if ctx.ready_models.len() > prioritized.len() {
                format!(
                    " ... ({} total; run `/models list` to view all)",
                    ctx.ready_models.len()
                )
            } else {
                String::new()
            };
            ctx.renderer
                .write_plain(&format!("  available: {}{suffix}", prioritized.join(", ")))?;
        }
        return Ok(CommandAction::Continue);
    };

    Ok(CommandAction::SwitchModel {
        model_spec: spec.to_owned(),
    })
}

async fn handle_effort_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(raw) = arg else {
        let snap = ctx.handle.snapshot().await?;
        let desc = snap
            .thinking
            .effort
            .map_or_else(|| "disabled".to_owned(), |e| e.as_str().to_owned());
        ctx.renderer.write_notice(&format!(
            "current thinking effort: {desc} (options: low | medium | high | xhigh | max | off)"
        ))?;
        return Ok(());
    };
    let thinking = parse_thinking_spec(raw)?;
    let event = medal_app::apply_thinking(ctx.handle, thinking, &mut ctx.cfg.thinking).await?;
    ctx.renderer.render_event(&event)
}

async fn handle_mode_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(raw) = arg else {
        ctx.renderer.write_notice(&format!(
            "current policy mode: {} (options: standard | plan | auto-edit | bypass-approvals | dangerously-bypass-all)",
            format_policy_mode(*ctx.policy_mode)
        ))?;
        return Ok(());
    };
    let target = parse_policy_mode(raw)?;
    apply_policy_mode(target, ctx).await
}

async fn handle_plan_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    match arg {
        Some(a) if matches!(a.to_ascii_lowercase().as_str(), "off" | "exit" | "done") => {
            if *ctx.policy_mode != PolicyMode::Plan {
                ctx.renderer.write_notice("not currently in plan mode")?;
                return Ok(CommandAction::Continue);
            }
            let restore = (*ctx.previous_non_plan_mode).unwrap_or(PolicyMode::Standard);
            apply_policy_mode(restore, ctx).await?;
            Ok(CommandAction::Continue)
        }
        Some(task) => {
            if *ctx.policy_mode != PolicyMode::Plan {
                *ctx.previous_non_plan_mode = Some(*ctx.policy_mode);
                apply_policy_mode(PolicyMode::Plan, ctx).await?;
            }
            let task = crate::input::expand_at_mentions(task, &ctx.cfg.workspace_root).final_prompt;
            Ok(CommandAction::SubmitPrompt {
                prompt: format!(
                    "You are in read-only Plan mode. Inspect the relevant workspace files, analyze constraints and trade-offs, and produce a clear step-by-step plan without modifying files.\n\nTask:\n{task}"
                ),
                label: Some("plan".to_owned()),
                temporary_mode: None,
                temporary_thinking: None,
                temporary_model: None,
            })
        }
        None => {
            if *ctx.policy_mode == PolicyMode::Plan {
                let restore = (*ctx.previous_non_plan_mode).unwrap_or(PolicyMode::Standard);
                apply_policy_mode(restore, ctx).await?;
            } else {
                *ctx.previous_non_plan_mode = Some(*ctx.policy_mode);
                apply_policy_mode(PolicyMode::Plan, ctx).await?;
            }
            Ok(CommandAction::Continue)
        }
    }
}

async fn apply_policy_mode<S: CommandSink>(
    target: PolicyMode,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    if ctx.cfg.read_only && target != PolicyMode::Plan {
        return Err(CliError::Config(
            "cannot change mode under --sandbox read-only".into(),
        ));
    }
    let event = medal_app::apply_policy_mode(
        ctx.handle,
        target,
        &mut ctx.cfg.policy_mode,
        ctx.policy_mode,
        ctx.previous_non_plan_mode,
    )
    .await?;
    ctx.renderer.render_event(&event)
}

async fn handle_permissions_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if let Some(raw) = arg {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("").to_ascii_lowercase();
        let rest = parts.next().map_or("", str::trim);
        match sub.as_str() {
            "reset" | "clear" => {
                ctx.handle.clear_session_approvals().await?;
                let _ = drain_local_ack(ctx.events, ctx.renderer, |evt| match evt {
                    AgentEvent::SessionApprovalsCleared { .. } => Some(()),
                    _ => None,
                })
                .await?;
                return Ok(CommandAction::Continue);
            }
            "add" => {
                let rule = parse_add_permission_rule(rest)?;
                return Ok(CommandAction::AddPermissionRule(rule));
            }
            "remove" | "rm" | "del" | "delete" => {
                let selector = rest.trim();
                if selector.is_empty() {
                    return Err(CliError::Parse(
                        "usage: /permissions remove <index|rule_id>".to_owned(),
                    ));
                }
                return Ok(CommandAction::RemovePermissionRule(selector.to_owned()));
            }
            "list" => {}
            other => {
                return Err(CliError::Parse(format!(
                    "unknown /permissions subcommand '{other}'; expected list, add, remove, or reset"
                )));
            }
        }
    }

    let snap = ctx.handle.snapshot().await?;
    let approved: Vec<String> = snap.session_approved_tools.into_iter().collect();
    let approved_str = if approved.is_empty() {
        "(none)".to_owned()
    } else {
        approved.join(", ")
    };
    let mut pattern_entries = Vec::new();
    for (tool, patterns) in &snap.session_approved_patterns {
        for pat in patterns {
            pattern_entries.push(format!("{tool}:{pat}"));
        }
    }
    let patterns_str = if pattern_entries.is_empty() {
        "(none)".to_owned()
    } else {
        pattern_entries.join(", ")
    };
    let mut out = String::new();
    let _ = writeln!(out, "Policy mode: {}", format_policy_mode(snap.policy_mode));
    let _ = writeln!(out, "OS sandbox:  {}", ctx.cfg.sandbox_enabled);
    let _ = writeln!(out, "Session approved tools: {approved_str}");
    let _ = writeln!(out, "Session approved patterns: {patterns_str}");
    let _ = writeln!(
        out,
        "Configured custom rules: {}",
        ctx.cfg.policy_rules.len()
    );
    for (idx, r) in ctx.cfg.policy_rules.iter().enumerate() {
        let _ = writeln!(
            out,
            "  [{:>2}] {} (action={:?}, cap={:?}, tool={:?}, hard_deny={})",
            idx + 1,
            r.id,
            r.action,
            r.capability,
            r.tool_pattern,
            r.hard_deny
        );
    }
    out.push_str(
        "Tip: /permissions add <allow|ask|deny> <capability> [pattern] | /permissions remove <index> | /permissions reset",
    );
    ctx.renderer.write_plain(&out)?;
    Ok(CommandAction::Continue)
}

fn parse_capability_kind(raw: &str) -> Result<Option<CapabilityKind>, CliError> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "*" | "any" | "all" => Ok(None),
        "pure" => Ok(Some(CapabilityKind::Pure)),
        "fs_read" | "read" => Ok(Some(CapabilityKind::FsRead)),
        "fs_write" | "write" => Ok(Some(CapabilityKind::FsWrite)),
        "process_exec" | "shell" | "exec" => Ok(Some(CapabilityKind::ProcessExec)),
        "network" | "net" => Ok(Some(CapabilityKind::Network)),
        "mcp_external" | "mcp" => Ok(Some(CapabilityKind::McpExternal)),
        "subagent" => Ok(Some(CapabilityKind::Subagent)),
        other => Err(CliError::Parse(format!(
            "unknown capability '{other}'; expected pure, fs_read, fs_write, process_exec, network, mcp_external, subagent, or *"
        ))),
    }
}

/// 解析 `/permissions add <allow|ask|deny|hard-deny> <capability> [pattern]` 参数为 [`PolicyRule`]。
pub(crate) fn parse_add_permission_rule(raw: &str) -> Result<PolicyRule, CliError> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    if tokens.len() < 2 || tokens.len() > 3 {
        return Err(CliError::Parse(
            "usage: /permissions add <allow|ask|deny|hard-deny> <capability> [tool_pattern]"
                .to_owned(),
        ));
    }
    let (action, hard_deny, action_slug) = match tokens[0].to_ascii_lowercase().as_str() {
        "allow" => (PolicyAction::Allow, false, "allow"),
        "ask" => (PolicyAction::Ask, false, "ask"),
        "deny" => (PolicyAction::Deny, false, "deny"),
        "hard-deny" | "hard_deny" => (PolicyAction::Deny, true, "hard-deny"),
        other => {
            return Err(CliError::Parse(format!(
                "unknown permission action '{other}'; expected allow, ask, deny, or hard-deny"
            )));
        }
    };
    let capability = parse_capability_kind(tokens[1])?;
    let tool_pattern = tokens
        .get(2)
        .copied()
        .filter(|pat| !pat.is_empty() && *pat != "*")
        .map(str::to_owned);
    if capability.is_none() && tool_pattern.is_none() {
        return Err(CliError::Parse(
            "wildcard capability '*' requires an explicit tool pattern (e.g. 'shell_*')".to_owned(),
        ));
    }
    let cap_slug = tokens[1]
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-")
        .replace('*', "any");
    let id = match &tool_pattern {
        Some(pat) => {
            let safe_pat: String = pat
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            format!("user-{action_slug}-{cap_slug}-{safe_pat}")
        }
        None => format!("user-{action_slug}-{cap_slug}"),
    };
    Ok(PolicyRule {
        id,
        tool_pattern,
        capability,
        action,
        hard_deny,
        reason: Some("configured via /permissions".to_owned()),
    })
}

async fn handle_compact_cmd<S: CommandSink>(
    focus: Option<String>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    ctx.handle.compact(focus).await?;
    let ack = drain_control_ack(ctx.events, ctx.renderer, |evt| match evt {
        AgentEvent::ContextCompacted { checkpoint_id, .. } => Some(*checkpoint_id),
        _ => None,
    });
    tokio::pin!(ack);
    let result = tokio::select! {
        res = &mut ack => res?,
        ctrl = tokio::signal::ctrl_c() => {
            ctrl?;
            ctx.handle.cancel().await?;
            ack.await?
        }
    };
    if let Some(checkpoint) = result {
        *ctx.head_entry_id = Some(checkpoint);
        ctx.file_tracker.clear();
    }
    Ok(())
}

async fn handle_context_cmd<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    ctx.renderer.render_context_breakdown(&snap.context)
}

async fn handle_cost_cmd<S: CommandSink>(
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

async fn handle_status_cmd<S: CommandSink>(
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

async fn handle_todos_cmd<S: CommandSink>(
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

async fn handle_bg_cmd<S: CommandSink>(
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

/// 校验并构造安全只读 `git diff` 参数列表：允许常用只读选项与相对路径/提交范围，严格拒绝危险标志。
pub(crate) fn parse_safe_diff_args(arg: Option<&str>) -> Result<Vec<String>, CliError> {
    let mut diff_args = vec!["diff".to_owned()];
    let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(diff_args);
    };

    let mut after_double_dash = false;
    for tok in raw.split_whitespace() {
        if after_double_dash {
            validate_safe_diff_pathspec(tok)?;
            diff_args.push(tok.to_owned());
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            diff_args.push("--".to_owned());
            continue;
        }
        if tok.starts_with('-') {
            if is_allowed_diff_flag(tok) {
                diff_args.push(tok.to_owned());
            } else {
                return Err(CliError::Parse(format!(
                    "unsupported or unsafe /diff option '{tok}'"
                )));
            }
            continue;
        }
        validate_safe_diff_ref_or_path(tok)?;
        diff_args.push(tok.to_owned());
    }
    Ok(diff_args)
}

fn is_allowed_diff_flag(tok: &str) -> bool {
    if matches!(
        tok,
        "--stat"
            | "--shortstat"
            | "--numstat"
            | "--name-only"
            | "--name-status"
            | "--staged"
            | "--cached"
            | "--summary"
            | "--word-diff"
            | "--no-color"
    ) {
        return true;
    }
    if let Some(mode) = tok.strip_prefix("--word-diff=") {
        return matches!(mode, "color" | "plain" | "porcelain" | "none");
    }
    if let Some(n) = tok.strip_prefix("-U") {
        return !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
            && n.parse::<usize>().is_ok();
    }
    if let Some(n) = tok.strip_prefix("--unified=") {
        return !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
            && n.parse::<usize>().is_ok();
    }
    false
}

fn validate_safe_diff_pathspec(tok: &str) -> Result<(), CliError> {
    if tok.is_empty() || tok.contains('\0') || tok.starts_with(":(") {
        return Err(CliError::Parse(format!(
            "unsafe /diff path argument '{tok}'"
        )));
    }
    let has_unsafe_component = Path::new(tok).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if has_unsafe_component {
        return Err(CliError::Parse(format!(
            "unsafe /diff path argument '{tok}' (only workspace-relative paths are allowed)"
        )));
    }
    Ok(())
}

fn validate_safe_diff_ref_or_path(tok: &str) -> Result<(), CliError> {
    if tok.is_empty() || tok.contains('\0') || tok.starts_with(":(") || tok.starts_with('-') {
        return Err(CliError::Parse(format!("unsafe /diff argument '{tok}'")));
    }
    let has_unsafe_component = Path::new(tok).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if has_unsafe_component {
        return Err(CliError::Parse(format!(
            "unsafe /diff argument '{tok}' (absolute or parent-traversing paths are not allowed)"
        )));
    }
    Ok(())
}

fn handle_diff_cmd<S: CommandSink>(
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

async fn handle_review_cmd<S: CommandSink>(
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

fn is_review_excluded_lockfile(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| REVIEW_EXCLUDED_LOCKFILES.contains(&name))
}

fn review_lockfile_pathspecs() -> Vec<String> {
    let mut specs = Vec::with_capacity(1 + REVIEW_EXCLUDED_LOCKFILES.len() * 2);
    specs.push(".".to_owned());
    for lock in REVIEW_EXCLUDED_LOCKFILES {
        specs.push(format!(":(exclude){lock}"));
        specs.push(format!(":(exclude)*/{lock}"));
    }
    specs
}

fn run_git_review_capture(workspace_root: &Path, prefix: &[&str]) -> Result<String, CliError> {
    let specs = review_lockfile_pathspecs();
    let mut args: Vec<&str> = Vec::with_capacity(prefix.len() + 1 + specs.len());
    args.extend_from_slice(prefix);
    args.push("--");
    args.extend(specs.iter().map(String::as_str));
    run_git_capture(workspace_root, &args)
}

fn push_review_skip_notice(
    out: &mut String,
    skipped_notices: &mut usize,
    omitted_skipped_notices: &mut usize,
    rel: &str,
    reason: &str,
) {
    if *skipped_notices < MAX_REVIEW_SKIPPED_NOTICES {
        *skipped_notices = skipped_notices.saturating_add(1);
        let _ = writeln!(
            out,
            "diff --git a/{rel} b/{rel}\nnew file (untracked)\n[{reason}]\n"
        );
    } else {
        *omitted_skipped_notices = omitted_skipped_notices.saturating_add(1);
    }
}

#[allow(clippy::too_many_lines)]
fn collect_untracked_review_section(workspace_root: &Path) -> Result<String, CliError> {
    let output = StdCommand::new("git")
        .args([
            "--no-optional-locks",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(workspace_root)
        .output()
        .map_err(|err| CliError::Config(format!("failed to invoke git: {err}")))?;
    if !output.status.success() {
        return Ok(String::new());
    }

    let mut out = String::new();
    let mut total_bytes = 0usize;
    let mut included_files = 0usize;
    let mut omitted_count = 0usize;
    let mut skipped_notices = 0usize;
    let mut omitted_skipped_notices = 0usize;

    for raw_entry in output.stdout.split(|&b| b == 0) {
        if raw_entry.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(raw_entry) else {
            continue;
        };
        let rel_path = Path::new(rel);
        if is_review_excluded_lockfile(rel_path) {
            continue;
        }
        if total_bytes >= MAX_REVIEW_UNTRACKED_TOTAL_BYTES
            || included_files >= MAX_REVIEW_UNTRACKED_FILES
        {
            omitted_count = omitted_count.saturating_add(1);
            continue;
        }
        let full_path = workspace_root.join(rel_path);
        let Ok(meta) = std::fs::symlink_metadata(&full_path) else {
            continue;
        };
        if meta.is_symlink() || !meta.is_file() {
            continue;
        }
        let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if file_len > MAX_REVIEW_UNTRACKED_FILE_BYTES {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                &format!(
                    "skipped oversized untracked file: {file_len} bytes > {MAX_REVIEW_UNTRACKED_FILE_BYTES} bytes"
                ),
            );
            continue;
        }
        if total_bytes.saturating_add(file_len) > MAX_REVIEW_UNTRACKED_TOTAL_BYTES {
            omitted_count = omitted_count.saturating_add(1);
            continue;
        }
        let Ok(bytes) = std::fs::read(&full_path) else {
            continue;
        };
        if bytes.len() > MAX_REVIEW_UNTRACKED_FILE_BYTES {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                &format!(
                    "skipped oversized untracked file: {} bytes > {MAX_REVIEW_UNTRACKED_FILE_BYTES} bytes",
                    bytes.len()
                ),
            );
            continue;
        }
        if total_bytes.saturating_add(bytes.len()) > MAX_REVIEW_UNTRACKED_TOTAL_BYTES {
            omitted_count = omitted_count.saturating_add(1);
            continue;
        }
        let is_binary = bytes.iter().take(8192).any(|&b| b == 0);
        let Ok(text) = std::str::from_utf8(&bytes) else {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                "skipped binary/non-UTF-8 untracked file",
            );
            continue;
        };
        if is_binary {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                "skipped binary untracked file",
            );
            continue;
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        included_files = included_files.saturating_add(1);
        let line_count = text.lines().count();
        let _ = writeln!(out, "diff --git a/{rel} b/{rel}");
        let _ = writeln!(out, "new file (untracked)");
        let _ = writeln!(out, "--- /dev/null");
        let _ = writeln!(out, "+++ b/{rel}");
        let _ = writeln!(out, "@@ -0,0 +1,{line_count} @@");
        for line in text.lines() {
            let _ = writeln!(out, "+{line}");
        }
        out.push('\n');
    }

    if omitted_skipped_notices > 0 {
        let _ = writeln!(
            out,
            "... [{omitted_skipped_notices} additional skipped untracked file notice(s) omitted]"
        );
    }
    if omitted_count > 0 {
        let _ = writeln!(
            out,
            "... [{omitted_count} additional untracked file(s) omitted due to {MAX_REVIEW_UNTRACKED_TOTAL_BYTES}-byte / {MAX_REVIEW_UNTRACKED_FILES}-file review cap]"
        );
    }
    Ok(out)
}

/// 收集 Git 变更并构造结构化代码审查提示词（供 `/review` 与 `medal review` 共用）。
pub fn prepare_review_prompt(
    workspace_root: &Path,
    uncommitted: bool,
    base: Option<&str>,
    commit: Option<&str>,
    extra_instructions: &str,
) -> Result<String, CliError> {
    if usize::from(uncommitted) + usize::from(base.is_some()) + usize::from(commit.is_some()) > 1
        || base
            .into_iter()
            .chain(commit)
            .any(|r| r.is_empty() || r.starts_with('-'))
    {
        return Err(CliError::Parse(
            "use one review scope and a valid Git ref".into(),
        ));
    }
    let (scope_label, diff_text) = if let Some(sha) = commit {
        (
            format!("commit {sha}"),
            run_git_review_capture(workspace_root, &["show", "--stat", "--patch", sha])?,
        )
    } else if let Some(base_ref) = base {
        let range = format!("{base_ref}...HEAD");
        (
            format!("changes against base '{base_ref}'"),
            run_git_review_capture(workspace_root, &["diff", &range])?,
        )
    } else {
        let status = run_git_capture(workspace_root, &["status", "--short"])?;
        let unstaged = run_git_review_capture(workspace_root, &["diff"])?;
        let staged = run_git_review_capture(workspace_root, &["diff", "--cached"])?;
        let untracked = collect_untracked_review_section(workspace_root)?;
        if status.trim().is_empty()
            && unstaged.trim().is_empty()
            && staged.trim().is_empty()
            && untracked.trim().is_empty()
        {
            if uncommitted {
                return Err(CliError::Config(
                    "no uncommitted changes found in workspace".to_owned(),
                ));
            }
            (
                "latest commit HEAD".to_owned(),
                run_git_review_capture(workspace_root, &["show", "--stat", "--patch", "HEAD"])?,
            )
        } else {
            let mut combined = String::new();
            if !status.trim().is_empty() {
                let _ = writeln!(combined, "Status:\n{}\n", status.trim_end());
            }
            if !staged.trim().is_empty() {
                let _ = writeln!(combined, "Staged diff:\n{}\n", staged.trim_end());
            }
            if !unstaged.trim().is_empty() {
                let _ = writeln!(combined, "Unstaged diff:\n{}\n", unstaged.trim_end());
            }
            if !untracked.trim().is_empty() {
                let _ = writeln!(combined, "Untracked new files:\n{}\n", untracked.trim_end());
            }
            ("uncommitted working tree changes".to_owned(), combined)
        }
    };

    if diff_text.trim().is_empty() {
        return Err(CliError::Config(format!("no diff found for {scope_label}")));
    }

    let bounded_diff: String = diff_text.chars().take(MAX_REVIEW_DIFF_CHARS).collect();
    let truncated_note = if diff_text.chars().count() > MAX_REVIEW_DIFF_CHARS {
        "\n... [diff truncated for review prompt; use read_file for full files]\n"
    } else {
        ""
    };

    let mut prompt = format!(
        "Perform a thorough, factual code review of {scope_label}.\nFocus on bugs, security/safety risks, edge cases, missing tests, and subtle regressions. Cite exact file paths and line numbers.\n"
    );
    if !extra_instructions.trim().is_empty() {
        let focus = crate::input::expand_at_mentions(extra_instructions.trim(), workspace_root);
        let _ = writeln!(prompt, "\nAdditional focus:\n{}", focus.final_prompt);
    }
    let _ = write!(prompt, "\n```diff\n{bounded_diff}{truncated_note}\n```");
    Ok(prompt)
}

fn handle_init_cmd<S: CommandSink>(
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

fn handle_memory_cmd<S: CommandSink>(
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

async fn handle_tools_cmd<S: CommandSink>(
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

fn handle_models_slash_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let tokens: Vec<&str> = arg.unwrap_or("").split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] => render_models_list(None, ctx).map(|()| CommandAction::Continue),
        ["list", provider] => {
            render_models_list(Some(provider), ctx).map(|()| CommandAction::Continue)
        }
        ["show", model_id] => render_model_details(model_id, ctx).map(|()| CommandAction::Continue),
        ["sync"] => Ok(CommandAction::SyncModelsCatalog),
        [other] if !other.eq_ignore_ascii_case("show") => {
            render_models_list(Some(other), ctx).map(|()| CommandAction::Continue)
        }
        _ => Err(CliError::Parse(
            "usage: /models [list [provider] | show <model_id> | sync]".to_owned(),
        )),
    }
}

fn render_models_list<S: CommandSink>(
    provider: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let entries = ctx.catalog.list_entries(provider);
    if entries.is_empty() {
        ctx.renderer.write_notice("no matching models in catalog")?;
        return Ok(());
    }
    let mut out = format!(
        "{:<14} {:<32} {:<18} {:<9} {:<8} PRICE($/1M)\n",
        "PROVIDER", "MODEL", "PROTOCOL", "CONTEXT", "OUTPUT"
    );
    for entry in entries.iter().take(60) {
        let price = entry.pricing.map_or_else(
            || "-".to_owned(),
            |p| format!("${:.2}/${:.2}", p.input_per_mtok, p.output_per_mtok),
        );
        let _ = writeln!(
            out,
            "{:<14} {:<32} {:<18} {:<9} {:<8} {}",
            entry.provider_id,
            entry.model_id,
            format!("{:?}", entry.protocol),
            entry.capabilities.context_window,
            entry.capabilities.max_output_tokens,
            price
        );
    }
    if entries.len() > 60 {
        let _ = writeln!(
            out,
            "... ({} total; filter with '/models list <provider>')",
            entries.len()
        );
    }
    ctx.renderer.write_plain(out.trim_end())
}

fn render_model_details<S: CommandSink>(
    model_id: &str,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let entry = ctx
        .catalog
        .lookup(None, model_id)
        .or_else(|| {
            model_id
                .split_once('/')
                .and_then(|(p, m)| ctx.catalog.lookup(Some(p), m))
        })
        .ok_or_else(|| CliError::Config(format!("model '{model_id}' not found in catalog")))?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Model:        {} ({})",
        entry.model_id, entry.display_name
    );
    let _ = writeln!(out, "Provider:     {}", entry.provider_id);
    let _ = writeln!(out, "Protocol:     {:?}", entry.protocol);
    let _ = writeln!(
        out,
        "Base URL:     {}",
        entry.base_url.as_deref().unwrap_or("(default)")
    );
    let _ = writeln!(out, "Context:      {}", entry.capabilities.context_window);
    let _ = writeln!(
        out,
        "Max output:   {}",
        entry.capabilities.max_output_tokens
    );
    let _ = writeln!(
        out,
        "Thinking:     {}",
        entry.capabilities.supports_thinking
    );
    let _ = writeln!(
        out,
        "Compaction:   {} tokens",
        entry.recommended_budget().compaction_trigger_tokens()
    );
    if let Some(p) = entry.pricing {
        let _ = writeln!(
            out,
            "Pricing:      ${:.2}/1M in, ${:.2}/1M out",
            p.input_per_mtok, p.output_per_mtok
        );
    }
    ctx.renderer.write_plain(out.trim_end())
}

fn handle_config_slash_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    match arg.map(str::to_ascii_lowercase).as_deref() {
        None | Some("show") => {
            let report = format_config_report(ctx.cfg);
            ctx.renderer.write_plain(&report)?;
            Ok(CommandAction::Continue)
        }
        Some("path") => {
            let global_cfg = crate::config::default_global_config_path();
            let auth_file = crate::auth::default_auth_path(&ctx.cfg.medal_home);
            let proj_cfg = ctx.cfg.workspace_root.join(".medal.toml");
            let report = format!(
                "medal_home:     {}\nglobal_config:  {} (exists={})\nauth_file:      {} (exists={})\nproject_config: {} (exists={}, trusted={})\nsession_dir:    {}\ncatalog_cache:  {}",
                ctx.cfg.medal_home.display(),
                global_cfg.display(),
                global_cfg.is_file(),
                auth_file.display(),
                auth_file.is_file(),
                proj_cfg.display(),
                proj_cfg.is_file(),
                ctx.cfg.trust_project_config,
                ctx.cfg.session_dir.display(),
                ctx.cfg.cache_path.display(),
            );
            ctx.renderer.write_plain(&report)?;
            Ok(CommandAction::Continue)
        }
        Some("edit") => Ok(CommandAction::OpenSettings),
        Some("reload") => Ok(CommandAction::ReloadConfig),
        Some(other) => Err(CliError::Parse(format!(
            "unknown /config subcommand '{other}'; expected show, path, edit, or reload"
        ))),
    }
}

async fn handle_doctor_slash_cmd<S: CommandSink>(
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

fn handle_fullscreen_cmd(arg: Option<&str>) -> Result<CommandAction, CliError> {
    match arg.map(str::to_ascii_lowercase).as_deref() {
        None | Some("toggle") => Ok(CommandAction::SetFullscreen(None)),
        Some("on" | "true" | "1") => Ok(CommandAction::SetFullscreen(Some(true))),
        Some("off" | "false" | "0") => Ok(CommandAction::SetFullscreen(Some(false))),
        Some(other) => Err(CliError::Parse(format!(
            "unknown /fullscreen option '{other}'; expected on, off, or toggle"
        ))),
    }
}

fn handle_statusbar_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    match arg.map(str::to_ascii_lowercase).as_deref() {
        None | Some("edit") => Ok(CommandAction::OpenStatusBar),
        Some("reset") => {
            ctx.renderer
                .write_notice("/statusbar reset is available interactively inside the rich TUI.")?;
            Ok(CommandAction::Continue)
        }
        Some(other) if medal_tui::StatusBarPreset::parse(other).is_some() => {
            ctx.renderer.write_notice(&format!(
                "/statusbar preset '{other}' can be applied and customized interactively inside the rich TUI."
            ))?;
            Ok(CommandAction::Continue)
        }
        Some(other) => Err(CliError::Parse(format!(
            "unknown /statusbar option '{other}'; expected edit, balanced, rich, minimal, compact, or reset"
        ))),
    }
}

/// 格式化脱敏后的生效配置总览（供 `/config` 与 `medal config show` 共用）。
pub fn format_config_report(cfg: &ResolvedConfig) -> String {
    let mut out = String::from("Effective medal configuration:\n");
    let _ = writeln!(
        out,
        "  workspace:          {}",
        cfg.workspace_root.display()
    );
    let _ = writeln!(out, "  medal_home:         {}", cfg.medal_home.display());
    let _ = writeln!(out, "  session_dir:        {}", cfg.session_dir.display());
    let _ = writeln!(out, "  catalog_cache:      {}", cfg.cache_path.display());
    let _ = writeln!(out, "  trust_project_cfg:  {}", cfg.trust_project_config);
    let _ = writeln!(out, "  ephemeral:          {}", cfg.ephemeral);
    let _ = writeln!(
        out,
        "  model:              {} (provider={}, protocol={:?})",
        cfg.model_id, cfg.catalog_entry.provider_id, cfg.catalog_entry.protocol
    );
    let _ = writeln!(
        out,
        "  base_url:           {}",
        cfg.base_url.as_deref().unwrap_or("(default)")
    );
    let _ = writeln!(
        out,
        "  api_key:            {}",
        if cfg.api_key.is_some() {
            format!("[configured · {}]", cfg.api_key_source.summary())
        } else {
            format!("[{}]", cfg.api_key_source.summary())
        }
    );
    let _ = writeln!(
        out,
        "  policy_mode:        {}",
        format_policy_mode(cfg.policy_mode)
    );
    let _ = writeln!(out, "  sandbox_enabled:    {}", cfg.sandbox_enabled);
    let _ = writeln!(
        out,
        "  sandbox_policy:     git_write={}, loopback={}, dev_caches={}, scrub_secrets={}",
        cfg.sandbox_prefs.allow_git_write,
        cfg.sandbox_prefs.allow_loopback,
        cfg.sandbox_prefs.include_dev_caches,
        cfg.sandbox_prefs.scrub_secrets
    );
    if !cfg.sandbox_prefs.extra_writable_paths.is_empty() {
        let paths: Vec<String> = cfg
            .sandbox_prefs
            .extra_writable_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let _ = writeln!(out, "  sandbox_writable:   {}", paths.join(", "));
    }
    if !cfg.sandbox_prefs.pass_env.is_empty() {
        let _ = writeln!(
            out,
            "  sandbox_pass_env:   {}",
            cfg.sandbox_prefs.pass_env.join(", ")
        );
    }
    if !cfg.sandbox_prefs.extra_scrub_env.is_empty() {
        let _ = writeln!(
            out,
            "  sandbox_scrub_env:  {}",
            cfg.sandbox_prefs.extra_scrub_env.join(", ")
        );
    }
    let _ = writeln!(
        out,
        "  thinking:           {:?} (effort={:?})",
        cfg.thinking.mode,
        cfg.thinking.effort.map(medal_core::ReasoningEffort::as_str)
    );
    let _ = writeln!(out, "  cache_ttl:          {:?}", cfg.cache_ttl);
    let _ = writeln!(
        out,
        "  context_window:     {} (compaction_trigger={}, max_output={})",
        cfg.budget.context_window,
        cfg.budget.compaction_trigger_tokens(),
        cfg.max_tokens
    );
    let steps_label = cfg
        .max_turn_steps
        .map_or_else(|| "unlimited".to_owned(), |n| n.to_string());
    let _ = writeln!(out, "  max_turn_steps:     {steps_label}");
    let _ = writeln!(
        out,
        "  memory_files:       {} loaded (enabled={})",
        cfg.memory_files.len(),
        cfg.load_project_memory
    );
    let _ = write!(
        out,
        "  tui:                fullscreen={}, mouse_scroll={}, line_numbers={}, status_bar={:?}",
        cfg.tui.fullscreen,
        cfg.tui.mouse_scroll,
        cfg.tui.markdown_line_numbers,
        cfg.tui.status_bar.layout
    );
    out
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

fn run_git_capture(workspace_root: &Path, args: &[&str]) -> Result<String, CliError> {
    let mut git = StdCommand::new("git");
    git.arg("--no-optional-locks");
    if let [sub @ ("show" | "diff"), rest @ ..] = args {
        git.args([*sub, "--no-ext-diff", "--no-textconv"])
            .args(rest);
    } else {
        git.args(args);
    }
    let output = git
        .current_dir(workspace_root)
        .output()
        .map_err(|err| CliError::Config(format!("failed to invoke git: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CliError::Config(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 消费单条快速控制面确认事件（例如 `PolicyModeChanged` / `SessionForked`）。
pub async fn drain_local_ack<T, F, S: CommandSink>(
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut S,
    match_fn: F,
) -> Result<Option<T>, CliError>
where
    F: FnMut(&AgentEvent) -> Option<T>,
{
    tokio::time::timeout(
        Duration::from_secs(10),
        drain_control_ack(events, renderer, match_fn),
    )
    .await
    .map_err(|_| {
        CliError::Config("timed out waiting for runtime control command response".to_owned())
    })?
}

/// 等待可能触发异步推理的控制指令（例如 `/compact`）确认完成。
pub async fn drain_control_ack<T, F, S: CommandSink>(
    events: &mut mpsc::Receiver<AgentEvent>,
    renderer: &mut S,
    mut match_fn: F,
) -> Result<Option<T>, CliError>
where
    F: FnMut(&AgentEvent) -> Option<T>,
{
    while let Some(evt) = events.recv().await {
        renderer.render_event(&evt)?;
        if let Some(val) = match_fn(&evt) {
            return Ok(Some(val));
        }
        if let AgentEvent::Error {
            message,
            recoverable,
            ..
        } = evt
        {
            return if recoverable {
                Ok(None)
            } else {
                Err(CliError::Config(message))
            };
        }
    }
    Err(CliError::Config(
        "session closed before control command acknowledged".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use medal_protocol::{SessionId, StopReason, TokenUsage, ToolCallId, TurnId};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn render_export_markdown_includes_tool_results_and_truncation_badges() {
        let sid = SessionId::new();
        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/demo".to_owned()),
                thinking: None,
                policy_mode: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2_000,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("run tests")],
            },
        );
        let turn_id = TurnId::new();
        let call_ok = ToolCallId::new("call_ok").unwrap();
        let call_err = ToolCallId::new("call_err").unwrap();
        let e3 = SessionEntry::new(
            Some(e2.id),
            3_000,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::ToolUse {
                    id: call_ok.clone(),
                    name: "shell_exec".to_owned(),
                    input: serde_json::json!({"command": "cargo test"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let e4 = SessionEntry::new(
            Some(e3.id),
            4_000,
            EntryPayload::ToolResults {
                turn_id,
                results: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: call_ok,
                        content: vec![
                            ToolOutputBlock::text("test result: ok.\n```nested```"),
                            ToolOutputBlock::TruncatedNotice {
                                original_bytes: 50_000,
                                kept_bytes: 32_768,
                                spill_path: Some("/tmp/spill-1.txt".to_owned()),
                            },
                        ],
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: call_err,
                        content: vec![ToolOutputBlock::text("permission denied")],
                        is_error: true,
                    },
                ],
                delegated_usage: TokenUsage::default(),
            },
        );

        let state = SessionState::from_entries(sid, vec![e1, e2, e3, e4]).unwrap();
        let branch = state.active_branch().unwrap();
        let md = render_export_content(&state, &branch, false).unwrap();

        assert!(
            md.contains("## Tool Results"),
            "missing Tool Results heading:\n{md}"
        );
        assert!(md.contains("### Tool Result `call_ok`\n"), "{md}");
        assert!(md.contains("test result: ok."), "{md}");
        assert!(
            md.contains("````text"),
            "fence should expand past triple backticks:\n{md}"
        );
        assert!(
            md.contains("Truncated: kept 32768 of 50000 bytes (full output: `/tmp/spill-1.txt`)"),
            "{md}"
        );
        assert!(md.contains("### Tool Result `call_err` [ERROR]\n"), "{md}");
        assert!(md.contains("permission denied"), "{md}");
    }

    #[test]
    fn parse_safe_diff_args_allows_read_only_flags_and_blocks_dangerous_ones() {
        assert_eq!(parse_safe_diff_args(None).unwrap(), vec!["diff"]);
        assert_eq!(
            parse_safe_diff_args(Some("--stat --staged --no-color -U5 --unified=3")).unwrap(),
            vec![
                "diff",
                "--stat",
                "--staged",
                "--no-color",
                "-U5",
                "--unified=3"
            ]
        );
        assert_eq!(
            parse_safe_diff_args(Some(
                "--shortstat --numstat --name-only --name-status --cached --summary --word-diff --word-diff=plain main..HEAD -- src/lib.rs"
            ))
            .unwrap(),
            vec![
                "diff",
                "--shortstat",
                "--numstat",
                "--name-only",
                "--name-status",
                "--cached",
                "--summary",
                "--word-diff",
                "--word-diff=plain",
                "main..HEAD",
                "--",
                "src/lib.rs"
            ]
        );
        assert_eq!(
            parse_safe_diff_args(Some("HEAD~1")).unwrap(),
            vec!["diff", "HEAD~1"]
        );

        for dangerous in [
            "--ext-diff",
            "--output=/tmp/pwn",
            "--output /tmp/pwn",
            "-c core.pager=sh",
            "--exec-path=/tmp",
            "--upload-pack=sh",
            "--git-dir=/tmp",
            "--work-tree=/",
            "--textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-index /etc/passwd /dev/null",
            "--word-diff=evil",
            "-Uabc",
            "-- ../escape.rs",
            "-- /etc/passwd",
            "../escape.rs",
        ] {
            assert!(
                parse_safe_diff_args(Some(dangerous)).is_err(),
                "expected '{dangerous}' to be rejected"
            );
        }
    }

    #[test]
    fn prepare_review_prompt_excludes_lockfiles_and_includes_untracked_files() {
        let dir = tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        std::fs::create_dir_all(dir.path().join("web")).unwrap();
        std::fs::write(dir.path().join("src.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "v1-lock-content\n").unwrap();
        std::fs::write(dir.path().join("web/package-lock.json"), "{ \"v\": 1 }\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        // Modify tracked source + lockfiles + add untracked text, lockfile, binary, and oversized files.
        std::fs::write(dir.path().join("src.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "SECRET_LOCK_NOISE_ROOT\n").unwrap();
        std::fs::write(
            dir.path().join("web/package-lock.json"),
            "{ \"noise\": \"SECRET_LOCK_NOISE_NESTED\" }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("new_module.rs"),
            "pub fn hello_untracked() -> &'static str { \"hi\" }\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("uv.lock"), "UNTRACKED_LOCK_NOISE\n").unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 3, 4]).unwrap();
        std::fs::write(
            dir.path().join("huge.txt"),
            "x".repeat(MAX_REVIEW_UNTRACKED_FILE_BYTES + 100),
        )
        .unwrap();

        let prompt = prepare_review_prompt(dir.path(), true, None, None, "").unwrap();
        assert!(prompt.contains("pub fn v() -> u32 { 2 }"), "{prompt}");
        assert!(
            !prompt.contains("SECRET_LOCK_NOISE_ROOT"),
            "root Cargo.lock diff should be excluded:\n{prompt}"
        );
        assert!(
            !prompt.contains("SECRET_LOCK_NOISE_NESTED"),
            "nested package-lock.json diff should be excluded:\n{prompt}"
        );
        assert!(
            prompt.contains("hello_untracked"),
            "untracked new_module.rs should be included:\n{prompt}"
        );
        assert!(
            !prompt.contains("UNTRACKED_LOCK_NOISE"),
            "untracked uv.lock should be excluded:\n{prompt}"
        );
        assert!(
            prompt.contains("skipped binary") && prompt.contains("blob.bin"),
            "binary untracked file should be noted and skipped:\n{prompt}"
        );
        assert!(
            prompt.contains("skipped oversized untracked file") && prompt.contains("huge.txt"),
            "oversized untracked file should be noted and skipped:\n{prompt}"
        );
    }

    #[test]
    fn collect_untracked_review_section_caps_file_count_and_skipped_notices() {
        let dir = tempdir().unwrap();
        assert!(
            StdCommand::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );

        // 1. Over 100 small untracked files -> bounded at MAX_REVIEW_UNTRACKED_FILES with omission summary
        for i in 0..115 {
            std::fs::write(dir.path().join(format!("f_{i:03}.txt")), "hello\n").unwrap();
        }
        // 2. Over 20 oversized untracked files -> skipped notices capped at MAX_REVIEW_SKIPPED_NOTICES
        let oversized = "z".repeat(MAX_REVIEW_UNTRACKED_FILE_BYTES + 16);
        for i in 0..25 {
            std::fs::write(dir.path().join(format!("big_{i:02}.txt")), &oversized).unwrap();
        }

        let section = collect_untracked_review_section(dir.path()).unwrap();
        assert_eq!(
            section.matches("skipped oversized untracked file").count(),
            MAX_REVIEW_SKIPPED_NOTICES
        );
        assert!(
            section.contains("5 additional skipped untracked file notice(s) omitted"),
            "{section}"
        );
        assert!(
            section.contains("15 additional untracked file(s) omitted"),
            "{section}"
        );
    }

    #[test]
    fn parse_add_permission_rule_validates_actions_capabilities_and_patterns() {
        let r1 = parse_add_permission_rule("allow fs_write write_file").unwrap();
        assert_eq!(r1.action, PolicyAction::Allow);
        assert_eq!(r1.capability, Some(CapabilityKind::FsWrite));
        assert_eq!(r1.tool_pattern.as_deref(), Some("write_file"));
        assert!(!r1.hard_deny);

        let r2 = parse_add_permission_rule("deny process-exec").unwrap();
        assert_eq!(r2.action, PolicyAction::Deny);
        assert_eq!(r2.capability, Some(CapabilityKind::ProcessExec));
        assert_eq!(r2.tool_pattern, None);
        assert!(!r2.hard_deny);

        let r3 = parse_add_permission_rule("hard-deny * shell_*").unwrap();
        assert_eq!(r3.action, PolicyAction::Deny);
        assert_eq!(r3.capability, None);
        assert_eq!(r3.tool_pattern.as_deref(), Some("shell_*"));
        assert!(r3.hard_deny);

        assert!(parse_add_permission_rule("allow *").is_err());
        assert!(parse_add_permission_rule("allow bogus_cap").is_err());
        assert!(parse_add_permission_rule("nope fs_read").is_err());
        assert!(parse_add_permission_rule("allow").is_err());
    }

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
