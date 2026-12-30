//! 会话恢复（`--resume` / `-c` / `medal resume`）、分叉定位与历史条目摘要。

use std::io::{self, IsTerminal};

use medal_core::{SessionState, SessionStore};
use medal_protocol::{EntryId, EntryPayload, SessionId};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
use medal_store::JsonlSessionStore;

use crate::auth::AuthStore;
use crate::cli::Cli;
use crate::config::{
    self, ResumeCliOverrides, resolve_live_target_with_base_url_override,
    resolve_resumed_session_settings,
};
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
    SessionWiringOptions, build_provider, build_provider_for_interactive, resolve_entry_id_prefix,
    resolve_session_id_prefix, spawn_wired_session_with_options,
};

pub(crate) async fn resolve_initial_resume_id(
    cli: &Cli,
    session_dir: &std::path::Path,
) -> Result<Option<SessionId>, CliError> {
    if cli.continue_session {
        let store = JsonlSessionStore::new(session_dir);
        let metas = store.list_sessions().await?;
        let ws = std::fs::canonicalize(&cli.workspace).unwrap_or_else(|_| cli.workspace.clone());
        let ws_str = ws.display().to_string();
        let found = metas
            .iter()
            .find(|m| m.workspace_root.as_deref() == Some(ws_str.as_str()))
            .map(|m| m.id)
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
    if let Ok(exact) = raw.trim().parse::<SessionId>() {
        return Ok(Some(exact));
    }
    let metas = JsonlSessionStore::new(session_dir).list_sessions().await?;
    resolve_session_id_prefix(&metas, raw)
        .map(Some)
        .map_err(Into::into)
}

pub(crate) async fn resolve_initial_fork(
    cfg: &config::ResolvedConfig,
    resume_id: Option<SessionId>,
    raw_fork: Option<&str>,
) -> Result<Option<EntryId>, CliError> {
    let Some(query) = raw_fork else {
        return Ok(None);
    };
    if let Ok(exact) = query.trim().parse::<EntryId>() {
        return Ok(Some(exact));
    }
    let Some(sid) = resume_id else {
        return Err(CliError::Config(
            "--fork requires --resume <session_id> or -c/--continue".to_owned(),
        ));
    };
    let entries = JsonlSessionStore::new(&cfg.session_dir)
        .load_entries(&sid)
        .await?;
    let state = SessionState::from_entries(sid, entries)?;
    let branch = state.active_branch()?;
    resolve_entry_id_prefix(&branch, query)
        .map(Some)
        .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_startup_resume_settings(
    base_cfg: &config::ResolvedConfig,
    cli_base_url: Option<&str>,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    catalog: &mut ModelCatalog,
    auth_store: &AuthStore,
    session_id: SessionId,
    fork_query: Option<&str>,
    allow_auth_fallback: bool,
) -> Result<(config::ResolvedConfig, Option<EntryId>, Vec<String>), CliError> {
    apply_startup_resume_settings_with_env(
        base_cfg,
        cli_base_url,
        global_cfg,
        project_cfg,
        catalog,
        auth_store,
        session_id,
        fork_query,
        allow_auth_fallback,
        |k| std::env::var(k).ok(),
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) async fn apply_startup_resume_settings_with_env(
    base_cfg: &config::ResolvedConfig,
    cli_base_url: Option<&str>,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    catalog: &mut ModelCatalog,
    auth_store: &AuthStore,
    session_id: SessionId,
    fork_query: Option<&str>,
    allow_auth_fallback: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<(config::ResolvedConfig, Option<EntryId>, Vec<String>), CliError> {
    let entries = JsonlSessionStore::new(&base_cfg.session_dir)
        .load_entries(&session_id)
        .await?;
    let fork_id = if let Some(query) = fork_query {
        if let Ok(exact) = query.trim().parse::<EntryId>() {
            Some(exact)
        } else {
            let state = SessionState::from_entries(session_id, entries.clone())?;
            let branch = state.active_branch()?;
            Some(resolve_entry_id_prefix(&branch, query)?)
        }
    } else {
        None
    };

    let resumed = resolve_resumed_session_settings(
        session_id,
        entries,
        fork_id,
        &base_cfg.resume,
        ResumeCliOverrides {
            read_only: base_cfg.read_only,
            sandbox_enabled: base_cfg.sandbox_enabled,
            explicit_model: base_cfg.explicit_cli_model,
            explicit_provider: base_cfg.explicit_cli_provider,
            explicit_effort: base_cfg.explicit_cli_effort,
            explicit_mode: base_cfg.explicit_cli_mode,
        },
    )?;

    let mut next_cfg = base_cfg.clone();
    let mut warnings = resumed.warnings;
    let base_ready = build_provider(base_cfg).is_ok();

    if let Some(ref saved_model) = resumed.model {
        let target_label = resumed
            .provider
            .as_deref()
            .map_or_else(|| saved_model.clone(), |p| format!("{p}/{saved_model}"));
        let mut candidate_res = resolve_live_target_with_base_url_override(
            base_cfg,
            global_cfg,
            project_cfg,
            catalog,
            resumed.provider.as_deref(),
            saved_model,
            None,
            cli_base_url,
            auth_store,
            &env_lookup,
        );
        if let Ok(ref candidate) = candidate_res
            && candidate.base_url.is_some()
            && candidate.catalog_entry.protocol != WireProtocol::AnthropicMessages
            && catalog
                .lookup(
                    Some(&candidate.catalog_entry.provider_id),
                    &candidate.catalog_entry.model_id,
                )
                .is_none()
            && let Ok(Some(found)) =
                discover_gateway_model(&candidate.catalog_entry, candidate.api_key.as_deref()).await
        {
            catalog.insert(found);
            candidate_res = resolve_live_target_with_base_url_override(
                base_cfg,
                global_cfg,
                project_cfg,
                catalog,
                resumed.provider.as_deref(),
                saved_model,
                None,
                cli_base_url,
                auth_store,
                &env_lookup,
            );
            if let Ok(ref refreshed) = candidate_res {
                catalog.insert(refreshed.catalog_entry.clone());
            }
        }

        match candidate_res {
            Ok(candidate) => {
                if build_provider(&candidate).is_ok() || !allow_auth_fallback || !base_ready {
                    next_cfg = candidate;
                } else {
                    warnings.push(format!(
                        "resumed session model '{target_label}' has no configured credentials; falling back to '{}/{}' (run /login or /model to switch)",
                        base_cfg.catalog_entry.provider_id, base_cfg.model_id
                    ));
                }
            }
            Err(err) if allow_auth_fallback && base_ready => {
                warnings.push(format!(
                    "failed to resolve resumed session model '{target_label}' ({err}); falling back to '{}/{}'",
                    base_cfg.catalog_entry.provider_id, base_cfg.model_id
                ));
            }
            Err(err) => return Err(err),
        }
    }

    if let Some(saved_thinking) = resumed.thinking {
        if next_cfg.catalog_entry.capabilities.supports_thinking || !saved_thinking.is_enabled() {
            next_cfg.thinking = saved_thinking;
        } else {
            next_cfg.thinking = medal_core::ThinkingConfig::disabled();
        }
    } else if next_cfg.catalog_entry.capabilities.supports_thinking
        || !base_cfg.thinking.is_enabled()
    {
        next_cfg.thinking = base_cfg.thinking.clone();
    } else {
        next_cfg.thinking = medal_core::ThinkingConfig::disabled();
    }

    if let Some(saved_mode) = resumed.policy_mode {
        next_cfg.policy_mode = saved_mode;
    }

    Ok((next_cfg, fork_id, warnings))
}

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
    let metas = store.list_sessions().await?;
    if metas.is_empty() {
        if last || session_query.is_some() {
            return Err(CliError::Config("no saved sessions found to resume".into()));
        }
        println!("No sessions found in {}", resolved.session_dir.display());
        return Ok(());
    }

    let ws_str = resolved.workspace_root.display().to_string();
    let target_id = if let Some(query) = session_query {
        resolve_session_id_prefix(&metas, query)?
    } else if last {
        metas
            .iter()
            .find(|m| all || m.workspace_root.as_deref() == Some(ws_str.as_str()))
            .map(|m| m.id)
            .ok_or_else(|| {
                CliError::Config(format!(
                    "no recent session found for workspace '{ws_str}' (pass --all to search globally)"
                ))
            })?
    } else {
        println!("Recent sessions (pass 'medal resume <id|prefix>' or 'medal resume --last'):");
        print_session_table(&metas, &ws_str, all, 15);
        return Ok(());
    };

    let (mut resumed_cfg, fork_id, resume_warnings) = apply_startup_resume_settings(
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
            Some(target_id),
            fork_id,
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
        target_id,
        fork_id,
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
    target_id: SessionId,
    fork_id: Option<EntryId>,
    wiring_opts: &SessionWiringOptions,
    initial_prompt: Option<String>,
) -> Result<(), CliError> {
    if !cli.no_tui && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let (provider, provider_ready) = build_provider_for_interactive(resumed_cfg)?;
        let wired = spawn_wired_session_with_options(
            resumed_cfg,
            provider,
            Some(target_id),
            fork_id,
            wiring_opts,
        )
        .await?;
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
        let wired = spawn_wired_session_with_options(
            resumed_cfg,
            provider,
            Some(target_id),
            fork_id,
            wiring_opts,
        )
        .await?;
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
