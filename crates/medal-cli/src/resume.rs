//! 会话恢复（`--resume` / `-c` / `medal resume`）、分叉定位与历史条目摘要。

use std::io::{self, IsTerminal};

use medal_app::sessions::{history as session_history, resume::PreparedResume};
use medal_protocol::{EntryPayload, SessionId};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;

use crate::auth::AuthStore;
use crate::cli::Cli;
use crate::config::{self};
use crate::doctor::StartupIssue;
use crate::error::CliError;
use crate::repl::run_repl;
use crate::startup::{
    execute_headless_turn, make_wiring_options, resolve_headless_prompt,
    should_enable_interactive_tools,
};
use crate::subcommands::print_session_table;
use crate::tui_bridge::run_tui_session;
use crate::wiring::{
    SessionWiringOptions, build_provider, build_provider_for_interactive,
    spawn_wired_session_prepared,
};

pub(crate) async fn resolve_initial_resume_id(
    cli: &Cli,
    session_dir: &std::path::Path,
) -> Result<Option<SessionId>, CliError> {
    if cli.continue_session {
        let store = JsonlSessionStore::new(session_dir);
        let ws = std::fs::canonicalize(&cli.workspace).unwrap_or_else(|_| cli.workspace.clone());
        let ws_str = ws.display().to_string();
        let (_, recent) = store
            .recent_sessions(1, session_history::resume_filter(&ws_str, false, None))
            .await?;
        let found = recent.first().map(|m| m.id)
            .ok_or_else(|| {
                CliError::Config(format!(
                    "no previous session found for workspace '{ws_str}' (use 'medal sessions list --all' or 'medal resume --last --all')"
                ))
            })?;
        return Ok(Some(found));
    }

    let Some(raw) = cli.resume.as_deref() else {
        return Ok(None);
    };
    let store = JsonlSessionStore::new(session_dir);
    session_history::resolve_session_id(&store, raw)
        .await
        .map(Some)
        .map_err(Into::into)
}

pub(crate) use medal_bootstrap::resume::apply_startup_resume_settings;
#[cfg(test)]
pub(crate) use medal_bootstrap::resume::apply_startup_resume_settings_with_env;
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_resume_subcommand(
    cli: &Cli,
    resolved: &config::ResolvedConfig,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    mut catalog: ModelCatalog,
    auth_store: &AuthStore,
    startup_issues: Vec<StartupIssue>,
    session_query: Option<&str>,
    last: bool,
    all: bool,
    initial_prompt: Option<String>,
) -> Result<(), CliError> {
    let store = JsonlSessionStore::new(&resolved.session_dir);
    let ws_str = resolved.workspace_root.display().to_string();
    let target_id = if let Some(query) = session_query {
        session_history::resolve_session_id(&store, query).await?
    } else if last {
        let (total, recent) = store
            .recent_sessions(1, session_history::resume_filter(&ws_str, all, None))
            .await?;
        if total == 0 {
            return Err(CliError::Config("no saved sessions found to resume".into()));
        }
        recent.first().map(|m| m.id).ok_or_else(|| {
            CliError::Config(format!(
                "no recent session found for workspace '{ws_str}' (pass --all to search globally)"
            ))
        })?
    } else {
        let (total, recent) = store
            .recent_sessions(15, session_history::list_filter(&ws_str, all))
            .await?;
        if total == 0 {
            println!("No sessions found in {}", resolved.session_dir.display());
            return Ok(());
        }
        println!("Recent sessions (pass 'medal resume <id|prefix>' or 'medal resume --last'):");
        print_session_table(&recent, &ws_str);
        return Ok(());
    };

    let (mut resumed_cfg, prepared, resume_warnings) = apply_startup_resume_settings(
        resolved,
        cli.base_url.as_deref(),
        global_cfg,
        project_cfg,
        &mut catalog,
        auth_store,
        target_id,
        cli.fork.as_deref(),
        !cli.print,
    )
    .await?;
    resumed_cfg.explicit_cli_trust_project_config = resolved.explicit_cli_trust_project_config;

    let wiring_opts = make_wiring_options(
        should_enable_interactive_tools(cli.print, io::stdin().is_terminal()),
        &catalog,
        auth_store,
        global_cfg,
        project_cfg,
    );
    if cli.print {
        for warn in &resume_warnings {
            eprintln!("warning: {warn}");
        }
        let blocks =
            resolve_headless_prompt(initial_prompt.as_slice(), &resumed_cfg.workspace_root)?;
        return execute_headless_turn(
            cli,
            &resumed_cfg,
            Some(prepared),
            blocks,
            false,
            &wiring_opts,
        )
        .await;
    }
    Box::pin(launch_resumed_interactive(
        cli,
        &resumed_cfg,
        global_cfg,
        project_cfg,
        catalog,
        auth_store,
        startup_issues,
        resume_warnings,
        prepared,
        &wiring_opts,
        initial_prompt,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn launch_resumed_interactive(
    cli: &Cli,
    resumed_cfg: &config::ResolvedConfig,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    resumed_catalog: ModelCatalog,
    auth_store: &AuthStore,
    startup_issues: Vec<StartupIssue>,
    startup_notices: Vec<String>,
    prepared: PreparedResume,
    wiring_opts: &SessionWiringOptions,
    initial_prompt: Option<String>,
) -> Result<(), CliError> {
    if !cli.no_tui && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let (provider, provider_ready) = build_provider_for_interactive(resumed_cfg)?;
        let wired =
            spawn_wired_session_prepared(resumed_cfg, provider, prepared, wiring_opts).await?;
        Box::pin(run_tui_session(
            resumed_cfg,
            global_cfg.cloned(),
            project_cfg.cloned(),
            resumed_catalog,
            wired,
            auth_store.clone(),
            provider_ready,
            startup_issues,
            startup_notices,
            initial_prompt,
        ))
        .await
    } else {
        let provider = build_provider(resumed_cfg)?;
        let wired =
            spawn_wired_session_prepared(resumed_cfg, provider, prepared, wiring_opts).await?;
        Box::pin(run_repl(
            resumed_cfg,
            global_cfg.cloned(),
            project_cfg.cloned(),
            resumed_catalog,
            wired,
            startup_notices,
            initial_prompt,
        ))
        .await
    }
}

pub(crate) fn summarize_entry(payload: &EntryPayload) -> String {
    match payload {
        EntryPayload::SessionCreated { model, .. } => format!("SessionCreated({model})"),
        EntryPayload::UserMessage { .. } => "UserMessage".to_owned(),
        EntryPayload::AssistantMessage {
            stop_reason, usage, ..
        } => format!(
            "AssistantMessage({stop_reason:?}, in={}, out={})",
            usage.total_input_tokens(),
            usage.output_tokens
        ),
        EntryPayload::ToolResults { results, .. } => {
            format!("ToolResults({} result(s))", results.len())
        }
        EntryPayload::CompactionCheckpoint {
            estimated_tokens, ..
        } => format!("CompactionCheckpoint(~{estimated_tokens} tokens)"),
        EntryPayload::ModelAndPolicyChanged {
            previous,
            current,
            provider,
            previous_mode,
            current_mode,
        } => {
            format!(
                "ModelAndPolicyChanged({previous} -> {}/{current}, {previous_mode:?} -> {current_mode:?})",
                provider.as_deref().unwrap_or("?")
            )
        }
        EntryPayload::PolicyModeChanged { previous, current } => {
            format!("PolicyModeChanged({previous:?} -> {current:?})")
        }
        EntryPayload::ModelChanged {
            previous,
            current,
            provider,
        } => match provider {
            Some(pid) => format!("ModelChanged({previous} -> {pid}/{current})"),
            None => format!("ModelChanged({previous} -> {current})"),
        },
        EntryPayload::SessionRenamed { title } => {
            format!("SessionRenamed({title})")
        }
        EntryPayload::ApprovalRecorded {
            tool_name,
            decision,
            ..
        } => format!("ApprovalRecorded({tool_name}: {decision:?})"),
        _ => "OtherEntry".to_owned(),
    }
}
