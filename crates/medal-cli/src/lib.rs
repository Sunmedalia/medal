//! `medal` CLI 组合根（Layer 4）：串联配置加载、`models.dev` 目录、项目记忆、运行时装配与终端交互。

pub use medal_app::auth;
pub mod catalog_cache;
pub mod cli;
pub mod clipboard;
pub mod commands;
pub mod config;
pub mod controller;
pub mod doctor;
pub mod editor;
pub mod error;
pub mod input;
pub use medal_app::memory;
mod models;
pub mod output;
pub mod prompt;
pub mod render;
pub mod repl;
pub mod sandbox_install;
pub use medal_app::trust;
pub mod tui_bridge;
pub mod tui_ops;
pub mod update;
pub mod wiring;

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Read};

use medal_core::{SessionState, SessionStore};
use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, PolicyMode, SessionId, SessionMeta, StopReason,
};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
use medal_store::JsonlSessionStore;

use crate::auth::{AuthStore, default_auth_path, load_auth_store_lenient};
use crate::catalog_cache::{
    default_catalog_cache_path, default_medal_home, load_merged_catalog, sync_models_dev_cache,
};
use crate::cli::{
    Cli, CliCommand, ConfigAction, ModelsAction, OutputFormatArg, SandboxAction, SessionsAction,
};
use crate::commands::builtin::{
    format_config_report, prepare_review_prompt, render_export_content,
};
use crate::commands::discover_custom_commands;
use crate::config::{
    ResumeCliOverrides, default_global_config_path, load_project_config_with_trust, load_toml_file,
    load_toml_file_lenient, resolve_config_with_auth, resolve_live_target_with_base_url_override,
    resolve_resumed_session_settings,
};
use crate::doctor::{StartupIssue, collect_diagnostics_async, format_diagnostics_report};
use crate::error::CliError;
use crate::input::expand_at_mentions;
use crate::output::{HeadlessSink, write_last_message_file};
use crate::render::{TerminalRenderer, Theme};
use crate::repl::{ApprovalHandler, run_oneshot_blocks, run_oneshot_blocks_with_sink, run_repl};
use crate::tui_bridge::run_tui_session;
use crate::wiring::{
    SessionWiringOptions, build_provider, build_provider_for_interactive, resolve_entry_id_prefix,
    resolve_session_id_prefix, spawn_wired_session_with_options,
};

/// 按 <https://no-color.org/> 规范计算是否启用终端 ANSI 配色：空字符串 `NO_COLOR=""` 不禁用配色。
pub fn should_use_color(
    no_color_flag: bool,
    no_color_env: Option<&OsStr>,
    stdout_is_tty: bool,
) -> bool {
    !no_color_flag && no_color_env.is_none_or(OsStr::is_empty) && stdout_is_tty
}

/// 判断本次运行是否应注册需要交互式标准输入的工具（如 `ask_user`）。
/// 非 TTY 管道输入运行 `medal`（即便未传 `-p`）也必须禁用 `ask_user`，防止抢占管道 stdin。
pub const fn should_enable_interactive_tools(print_mode: bool, stdin_is_tty: bool) -> bool {
    !print_mode && stdin_is_tty
}

/// CLI 应用统一主入口，供二进制 `main.rs` 与集成测试调用。
#[allow(clippy::too_many_lines)]
pub async fn run_cli(mut cli: Cli) -> Result<(), CliError> {
    let no_color_env = std::env::var_os("NO_COLOR");
    let use_color = should_use_color(
        cli.no_color,
        no_color_env.as_deref(),
        io::stdout().is_terminal(),
    );

    if (cli.resume.is_some() || cli.continue_session)
        && matches!(cli.command, Some(CliCommand::Resume { .. }))
    {
        return Err(CliError::Config(
            "cannot combine --resume/-c with the 'resume' subcommand; specify the session in one place"
                .into(),
        ));
    }
    if cli.ephemeral
        && (cli.resume.is_some()
            || cli.continue_session
            || matches!(cli.command, Some(CliCommand::Resume { .. })))
    {
        return Err(CliError::Config(
            "--ephemeral cannot resume a saved session".into(),
        ));
    }
    let lenient = will_launch_tui(&cli)
        || matches!(
            cli.command,
            Some(CliCommand::Doctor | CliCommand::Sandbox { .. } | CliCommand::Update { .. })
        );
    let explicit_cli_trust_project_config = cli.trust_project_config;
    let LoadedConfigLayers {
        global_cfg,
        project_cfg,
        project_trusted,
        auth_store,
        startup_issues,
    } = load_config_layers_with_issues(&cli, lenient)?;
    if project_trusted && cli.config.is_none() {
        cli.trust_project_config = true;
    }
    let session_dir = config::resolve_session_dir(&cli, global_cfg.as_ref(), project_cfg.as_ref());

    let (mut resolved, mut catalog) = resolve_with_gateway(
        &cli,
        global_cfg.clone(),
        project_cfg.clone(),
        &auth_store,
        use_color,
    )
    .await?;
    resolved.explicit_cli_trust_project_config = explicit_cli_trust_project_config;
    if matches!(cli.command, Some(CliCommand::Review { .. })) {
        resolved.read_only = true;
        resolved.policy_mode = PolicyMode::Plan;
        resolved.explicit_cli_mode = true;
    }

    let resume_id = if matches!(cli.command, Some(CliCommand::Resume { .. })) {
        None
    } else {
        resolve_initial_resume_id(&cli, &session_dir).await?
    };
    let mut initial_fork_id: Option<EntryId> = None;
    let mut startup_resume_warnings: Vec<String> = Vec::new();
    if let Some(sid) = resume_id
        && is_session_execution_command(&cli)
    {
        let allow_auth_fallback = !cli.print && cli.command.is_none();
        let (resumed_cfg, resolved_fork, warnings) = apply_startup_resume_settings(
            &resolved,
            cli.base_url.as_deref(),
            global_cfg.as_ref(),
            project_cfg.as_ref(),
            &mut catalog,
            &auth_store,
            sid,
            cli.fork.as_deref(),
            allow_auth_fallback,
        )
        .await?;
        resolved = resumed_cfg;
        initial_fork_id = resolved_fork;
        startup_resume_warnings = warnings;
    }

    match cli.command.take() {
        Some(CliCommand::Models { action }) => {
            handle_models_command(
                action.unwrap_or(ModelsAction::List { provider: None }),
                &resolved,
                &catalog,
            )
            .await
        }
        Some(CliCommand::Sessions { action }) => {
            handle_sessions_command(
                action.unwrap_or(SessionsAction::List {
                    all: false,
                    limit: 20,
                }),
                &resolved,
            )
            .await
        }
        Some(CliCommand::Config { action }) => {
            handle_config_command(action.unwrap_or(ConfigAction::Show), &resolved);
            Ok(())
        }
        Some(CliCommand::Doctor) => {
            let custom_cmds =
                discover_custom_commands(&resolved.medal_home, &resolved.workspace_root);
            let checks = collect_diagnostics_async(
                resolved.clone(),
                default_auth_path(&resolved.medal_home),
                default_global_config_path(),
                custom_cmds.len(),
                startup_issues,
            )
            .await;
            println!("{}", format_diagnostics_report(&checks));
            Ok(())
        }
        Some(CliCommand::Sandbox { action }) => {
            handle_sandbox_command(action.unwrap_or(SandboxAction::Status), &resolved).await
        }
        Some(CliCommand::Update {
            check,
            version,
            repo,
        }) => handle_update_command(check, version, repo).await,
        Some(CliCommand::Run {
            prompt,
            auto_approve,
        }) => {
            for warn in &startup_resume_warnings {
                eprintln!("warning: {warn}");
            }
            let expanded = expand_at_mentions(&prompt.join(" "), &resolved.workspace_root);
            for warn in &expanded.warnings {
                eprintln!("warning: {warn}");
            }
            let blocks = expanded.into_content_blocks();
            let fork_id = match initial_fork_id {
                Some(id) => Some(id),
                None => resolve_initial_fork(&resolved, resume_id, cli.fork.as_deref()).await?,
            };
            let wiring_opts = make_wiring_options(
                false,
                &catalog,
                &auth_store,
                global_cfg.as_ref(),
                project_cfg.as_ref(),
            );
            if cli.output_format != OutputFormatArg::Text || cli.output_last_message.is_some() {
                return execute_headless_turn(
                    &cli,
                    &resolved,
                    resume_id,
                    fork_id,
                    blocks,
                    auto_approve,
                    &wiring_opts,
                )
                .await;
            }
            let provider = build_provider(&resolved)?;
            let wired = spawn_wired_session_with_options(
                &resolved,
                provider,
                resume_id,
                fork_id,
                &wiring_opts,
            )
            .await?;
            let mut renderer = TerminalRenderer::new(
                io::stdout(),
                Theme::new(resolved.use_color),
                resolved.catalog_entry.pricing,
            );
            let approval = if auto_approve {
                ApprovalHandler::AutoApprove
            } else {
                ApprovalHandler::Interactive
            };
            let stop = run_oneshot_blocks(blocks, wired, &mut renderer, approval).await?;
            if stop == StopReason::Cancelled {
                return Err(CliError::Interrupted);
            }
            Ok(())
        }
        Some(CliCommand::Exec {
            prompt,
            auto_approve,
        }) => {
            for warn in &startup_resume_warnings {
                eprintln!("warning: {warn}");
            }
            let blocks = resolve_headless_prompt(&prompt, &resolved.workspace_root)?;
            let fork_id = match initial_fork_id {
                Some(id) => Some(id),
                None => resolve_initial_fork(&resolved, resume_id, cli.fork.as_deref()).await?,
            };
            let wiring_opts = make_wiring_options(
                false,
                &catalog,
                &auth_store,
                global_cfg.as_ref(),
                project_cfg.as_ref(),
            );
            execute_headless_turn(
                &cli,
                &resolved,
                resume_id,
                fork_id,
                blocks,
                auto_approve,
                &wiring_opts,
            )
            .await
        }
        Some(CliCommand::Review {
            uncommitted,
            base,
            commit,
            instructions,
        }) => {
            for warn in &startup_resume_warnings {
                eprintln!("warning: {warn}");
            }
            resolved.read_only = true;
            resolved.policy_mode = PolicyMode::Plan;
            resolved.explicit_cli_mode = true;
            let ws = resolved.workspace_root.clone();
            let extra_joined = instructions.join(" ");
            let review_prompt = tokio::task::spawn_blocking(move || {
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
            let fork_id = match initial_fork_id {
                Some(id) => Some(id),
                None => resolve_initial_fork(&resolved, resume_id, cli.fork.as_deref()).await?,
            };
            let wiring_opts = make_wiring_options(
                false,
                &catalog,
                &auth_store,
                global_cfg.as_ref(),
                project_cfg.as_ref(),
            );
            execute_headless_turn(
                &cli,
                &resolved,
                resume_id,
                fork_id,
                vec![ContentBlock::text(review_prompt)],
                false,
                &wiring_opts,
            )
            .await
        }
        Some(CliCommand::Resume {
            session,
            last,
            all,
            initial_prompt,
        }) => {
            Box::pin(handle_resume_subcommand(
                &cli,
                &resolved,
                global_cfg.as_ref(),
                project_cfg.as_ref(),
                catalog,
                &auth_store,
                startup_issues,
                session.as_deref(),
                last,
                all,
                initial_prompt,
            ))
            .await
        }
        None => {
            if cli.print {
                for warn in &startup_resume_warnings {
                    eprintln!("warning: {warn}");
                }
                let blocks = resolve_headless_prompt(&cli.prompt, &resolved.workspace_root)?;
                let fork_id = match initial_fork_id {
                    Some(id) => Some(id),
                    None => resolve_initial_fork(&resolved, resume_id, cli.fork.as_deref()).await?,
                };
                let wiring_opts = make_wiring_options(
                    false,
                    &catalog,
                    &auth_store,
                    global_cfg.as_ref(),
                    project_cfg.as_ref(),
                );
                execute_headless_turn(
                    &cli,
                    &resolved,
                    resume_id,
                    fork_id,
                    blocks,
                    false,
                    &wiring_opts,
                )
                .await
            } else {
                let fork_id = match initial_fork_id {
                    Some(id) => Some(id),
                    None => resolve_initial_fork(&resolved, resume_id, cli.fork.as_deref()).await?,
                };
                let initial = (!cli.prompt.is_empty()).then(|| cli.prompt.join(" "));
                let interactive_tools =
                    should_enable_interactive_tools(cli.print, io::stdin().is_terminal());
                let wiring_opts = make_wiring_options(
                    interactive_tools,
                    &catalog,
                    &auth_store,
                    global_cfg.as_ref(),
                    project_cfg.as_ref(),
                );
                if !cli.no_tui && io::stdin().is_terminal() && io::stdout().is_terminal() {
                    let (provider, provider_ready) = build_provider_for_interactive(&resolved)?;
                    let wired = spawn_wired_session_with_options(
                        &resolved,
                        provider,
                        resume_id,
                        fork_id,
                        &wiring_opts,
                    )
                    .await?;
                    Box::pin(run_tui_session(
                        &resolved,
                        global_cfg,
                        project_cfg,
                        catalog,
                        wired,
                        auth_store,
                        provider_ready,
                        startup_issues,
                        startup_resume_warnings,
                        initial,
                    ))
                    .await
                } else {
                    let provider = build_provider(&resolved)?;
                    let wired = spawn_wired_session_with_options(
                        &resolved,
                        provider,
                        resume_id,
                        fork_id,
                        &wiring_opts,
                    )
                    .await?;
                    Box::pin(run_repl(
                        &resolved,
                        global_cfg,
                        project_cfg,
                        catalog,
                        wired,
                        startup_resume_warnings,
                        initial,
                    ))
                    .await
                }
            }
        }
    }
}

fn will_launch_tui(cli: &Cli) -> bool {
    !cli.print
        && !cli.no_tui
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && matches!(cli.command, None | Some(CliCommand::Resume { .. }))
}

struct LoadedConfigLayers {
    global_cfg: Option<config::FileConfig>,
    project_cfg: Option<config::FileConfig>,
    project_trusted: bool,
    auth_store: AuthStore,
    startup_issues: Vec<StartupIssue>,
}

fn load_config_layers_with_issues(
    cli: &Cli,
    lenient: bool,
) -> Result<LoadedConfigLayers, CliError> {
    let mut issues = Vec::new();
    let medal_home = default_medal_home();
    let auth_path = default_auth_path(&medal_home);
    let (auth_store, auth_err) = load_auth_store_lenient(&auth_path);
    if let Some(err) = auth_err {
        issues.push(StartupIssue::InvalidAuthFile {
            path: auth_path,
            error: err,
        });
    }

    let cache_path = default_catalog_cache_path();
    if cache_path.is_absolute()
        && cache_path.is_file()
        && std::fs::read_to_string(&cache_path)
            .ok()
            .and_then(|raw| ModelCatalog::from_models_dev_json(&raw).ok())
            .is_none()
    {
        issues.push(StartupIssue::CorruptedCatalogCache {
            path: cache_path,
            error: "invalid models.dev cache JSON".to_owned(),
        });
    }

    if let Some(explicit_path) = &cli.config {
        let loaded = load_toml_file(explicit_path)?.ok_or_else(|| {
            CliError::Config(format!(
                "config file '{}' not found",
                explicit_path.display()
            ))
        })?;
        return Ok(LoadedConfigLayers {
            global_cfg: None,
            project_cfg: Some(loaded),
            project_trusted: false,
            auth_store,
            startup_issues: issues,
        });
    }

    let global_path = default_global_config_path();
    let glob = if global_path.is_absolute() {
        if lenient {
            let (cfg, err) = load_toml_file_lenient(&global_path);
            if let Some(detail) = err {
                issues.push(StartupIssue::InvalidGlobalConfig {
                    path: global_path,
                    error: detail,
                });
            }
            cfg
        } else {
            load_toml_file(&global_path)?
        }
    } else {
        None
    };

    let (proj, project_trusted) = load_project_config_with_trust(
        &cli.workspace,
        &medal_home,
        cli.trust_project_config,
        !cli.ephemeral,
    )?;
    Ok(LoadedConfigLayers {
        global_cfg: glob,
        project_cfg: proj,
        project_trusted,
        auth_store,
        startup_issues: issues,
    })
}

const fn is_session_execution_command(cli: &Cli) -> bool {
    matches!(
        cli.command,
        None | Some(
            CliCommand::Run { .. }
                | CliCommand::Exec { .. }
                | CliCommand::Review { .. }
                | CliCommand::Resume { .. }
        )
    )
}

async fn resolve_initial_resume_id(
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

async fn resolve_initial_fork(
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

async fn execute_headless_turn(
    cli: &Cli,
    resolved: &config::ResolvedConfig,
    resume_id: Option<SessionId>,
    fork_id: Option<EntryId>,
    prompt_blocks: Vec<ContentBlock>,
    auto_approve: bool,
    wiring_opts: &SessionWiringOptions,
) -> Result<(), CliError> {
    let provider = build_provider(resolved)?;
    let wired =
        spawn_wired_session_with_options(resolved, provider, resume_id, fork_id, wiring_opts)
            .await?;
    let session_id = wired.session_id;

    let renderer = (cli.output_format == OutputFormatArg::Text).then(|| {
        TerminalRenderer::new(
            io::stdout(),
            Theme::new(resolved.use_color),
            resolved.catalog_entry.pricing,
        )
    });
    let mut sink = HeadlessSink::new(
        cli.output_format,
        io::stdout(),
        renderer,
        resolved.catalog_entry.pricing,
    )
    .ok_or_else(|| CliError::Config("failed to initialize output sink".to_owned()))?;

    let approval = if auto_approve {
        ApprovalHandler::AutoApprove
    } else if !io::stdin().is_terminal() || cli.output_format != OutputFormatArg::Text {
        ApprovalHandler::DenyAll
    } else {
        ApprovalHandler::Interactive
    };
    let stop = run_oneshot_blocks_with_sink(prompt_blocks, wired, &mut sink, approval).await?;
    let last_text = sink.finish(session_id, &resolved.model_id, stop)?;
    match stop {
        StopReason::Failed => return Err(CliError::TurnFailed),
        StopReason::MaxSteps => return Err(CliError::MaxSteps),
        StopReason::Cancelled => return Err(CliError::Interrupted),
        _ => {}
    }
    if let Some(out_path) = &cli.output_last_message {
        write_last_message_file(out_path, &last_text)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_startup_resume_settings(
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
async fn apply_startup_resume_settings_with_env(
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
async fn handle_resume_subcommand(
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
    startup_issues: Vec<doctor::StartupIssue>,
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

fn make_wiring_options(
    interactive: bool,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
) -> SessionWiringOptions {
    SessionWiringOptions {
        interactive,
        catalog: Some(catalog.clone()),
        auth_store: Some(auth_store.clone()),
        global_cfg: global_cfg.cloned(),
        project_cfg: project_cfg.cloned(),
    }
}

fn resolve_headless_prompt(
    args: &[String],
    workspace: &std::path::Path,
) -> Result<Vec<ContentBlock>, CliError> {
    // 只解析用户明确传入的 @path（含图片/PDF/Notebook 多模态附件），管道和生成内容按原文处理。
    let expanded = expand_at_mentions(&args.join(" "), workspace);
    let piped = if io::stdin().is_terminal() {
        None
    } else {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_owned();
        (!trimmed.is_empty()).then_some(trimmed)
    };

    let has_text = !expanded.final_prompt.trim().is_empty();
    let has_media = !expanded.media_blocks.is_empty();
    let mut blocks = Vec::new();
    match (piped, has_text) {
        (Some(stdin_text), true) => {
            blocks.push(ContentBlock::text(format!(
                "{}\n\n{stdin_text}",
                expanded.final_prompt
            )));
        }
        (Some(stdin_text), false) => {
            blocks.push(ContentBlock::text(stdin_text));
        }
        (None, true) => {
            blocks.push(ContentBlock::text(expanded.final_prompt));
        }
        (None, false) if has_media => {}
        (None, false) => {
            return Err(CliError::Parse(
                "no prompt provided (pass prompt arguments or pipe stdin)".to_owned(),
            ));
        }
    }
    blocks.extend(expanded.media_blocks);
    Ok(blocks)
}

async fn resolve_with_gateway(
    cli: &Cli,
    global: Option<config::FileConfig>,
    project: Option<config::FileConfig>,
    auth_store: &AuthStore,
    use_color: bool,
) -> Result<(config::ResolvedConfig, ModelCatalog), CliError> {
    let cache_path = default_catalog_cache_path();
    let mut catalog = if cache_path.is_absolute() {
        load_merged_catalog(&cache_path)
    } else {
        ModelCatalog::builtin()
    };
    let resolve = |catalog: &ModelCatalog| {
        resolve_config_with_auth(
            cli,
            global.clone(),
            project.clone(),
            catalog,
            use_color,
            auth_store,
            |name| std::env::var(name).ok(),
        )
    };
    let mut cfg = resolve(&catalog)?;
    let entry = &cfg.catalog_entry;
    let needs_model = match cli.command {
        Some(
            CliCommand::Sessions { .. }
            | CliCommand::Config { .. }
            | CliCommand::Doctor
            | CliCommand::Sandbox { .. }
            | CliCommand::Update { .. }
            | CliCommand::Models {
                action: Some(ModelsAction::Sync | ModelsAction::Show { .. }),
            },
        ) => false,
        Some(CliCommand::Models { .. }) => cli.model.is_some(),
        _ => true,
    };
    if needs_model
        && cfg.base_url.is_some()
        && entry.protocol != WireProtocol::AnthropicMessages
        && catalog
            .lookup(Some(&entry.provider_id), &entry.model_id)
            .is_none()
    {
        match discover_gateway_model(entry, cfg.api_key.as_deref()).await {
            Ok(Some(found)) => {
                catalog.insert(found);
                cfg = resolve(&catalog)?;
                catalog.insert(cfg.catalog_entry.clone());
            }
            Ok(None) => {
                tracing::debug!("gateway did not list this model, using configured defaults");
            }
            Err(_) => {
                tracing::debug!("gateway model discovery unavailable, using configured defaults");
            }
        }
    }
    Ok((cfg, catalog))
}

async fn handle_models_command(
    action: ModelsAction,
    cfg: &config::ResolvedConfig,
    catalog: &ModelCatalog,
) -> Result<(), CliError> {
    match action {
        ModelsAction::Sync => {
            let count = sync_models_dev_cache(&cfg.cache_path).await?;
            println!(
                "Synced {count} model entries from models.dev into {}",
                cfg.cache_path.display()
            );
            Ok(())
        }
        ModelsAction::List { provider } => {
            let entries = catalog.list_entries(provider.as_deref());
            println!(
                "{:<14} {:<34} {:<20} {:<10} {:<8} PRICE(IN/OUT $/1M)",
                "PROVIDER", "MODEL", "PROTOCOL", "CONTEXT", "OUTPUT"
            );
            for entry in entries {
                let price = entry.pricing.map_or_else(
                    || "-".to_owned(),
                    |p| format!("${:.2} / ${:.2}", p.input_per_mtok, p.output_per_mtok),
                );
                println!(
                    "{:<14} {:<34} {:<20} {:<10} {:<8} {}",
                    entry.provider_id,
                    entry.model_id,
                    format!("{:?}", entry.protocol),
                    entry.capabilities.context_window,
                    entry.capabilities.max_output_tokens,
                    price
                );
            }
            Ok(())
        }
        ModelsAction::Show { model_id } => {
            let entry = catalog
                .lookup(None, &model_id)
                .or_else(|| {
                    model_id
                        .split_once('/')
                        .and_then(|(p, m)| catalog.lookup(Some(p), m))
                })
                .ok_or_else(|| {
                    CliError::Config(format!("model '{model_id}' not found in catalog"))
                })?;
            println!("Model:         {} ({})", entry.model_id, entry.display_name);
            println!("Provider:      {}", entry.provider_id);
            println!("Protocol:      {:?}", entry.protocol);
            println!(
                "Base URL:      {}",
                entry.base_url.as_deref().unwrap_or("(default)")
            );
            println!("Context:       {}", entry.capabilities.context_window);
            println!("Max output:    {}", entry.capabilities.max_output_tokens);
            println!("Thinking:      {}", entry.capabilities.supports_thinking);
            println!(
                "Prompt cache:  {}",
                entry.capabilities.supports_prompt_cache
            );
            println!(
                "Compaction:    {} tokens",
                entry.recommended_budget().compaction_trigger_tokens()
            );
            if let Some(p) = entry.pricing {
                println!(
                    "Pricing:       ${:.2}/1M in, ${:.2}/1M out",
                    p.input_per_mtok, p.output_per_mtok
                );
            }
            Ok(())
        }
    }
}

async fn handle_sessions_command(
    action: SessionsAction,
    cfg: &config::ResolvedConfig,
) -> Result<(), CliError> {
    let store = JsonlSessionStore::new(&cfg.session_dir);
    let ws_str = cfg.workspace_root.display().to_string();

    match action {
        SessionsAction::List { all, limit } => {
            let sessions = store.list_sessions().await?;
            if sessions.is_empty() {
                println!("No sessions found in {}", cfg.session_dir.display());
                return Ok(());
            }
            print_session_table(&sessions, &ws_str, all, limit);
            Ok(())
        }
        SessionsAction::Show { session_id } => {
            let metas = store.list_sessions().await?;
            let sid = resolve_session_id_prefix(&metas, &session_id)?;
            let entries = store.load_entries(&sid).await?;
            let state = SessionState::from_entries(sid, entries)?;
            let branch = state.active_branch()?;
            println!(
                "Session: {sid} | model={} | title={:?} | head={:?} | active_entries={}",
                state.model().unwrap_or("-"),
                state.title().unwrap_or("(untitled)"),
                state.head(),
                branch.len()
            );
            for (idx, entry) in branch.iter().enumerate() {
                println!(
                    "  [{idx:>3}] {}  {}",
                    entry.id,
                    summarize_entry(&entry.payload)
                );
            }
            Ok(())
        }
        SessionsAction::Rename { session_id, title } => {
            let new_title = title.join(" ").trim().to_owned();
            if new_title.is_empty() {
                return Err(CliError::Parse(
                    "session title must not be empty".to_owned(),
                ));
            }
            let metas = store.list_sessions().await?;
            let sid = resolve_session_id_prefix(&metas, &session_id)?;
            let entries = store.load_entries(&sid).await?;
            let state = SessionState::from_entries(sid, entries)?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            let entry = medal_protocol::SessionEntry::new(
                state.head(),
                now,
                EntryPayload::SessionRenamed {
                    title: new_title.clone(),
                },
            );
            store.append(&sid, &entry).await?;
            println!("Renamed session {sid} -> '{new_title}'");
            Ok(())
        }
        SessionsAction::Export {
            session_id,
            output,
            json,
        } => {
            let metas = store.list_sessions().await?;
            let sid = resolve_session_id_prefix(&metas, &session_id)?;
            let entries = store.load_entries(&sid).await?;
            let state = SessionState::from_entries(sid, entries)?;
            let branch = state.active_branch()?;
            let rendered = render_export_content(&state, &branch, json)?;
            if let Some(path) = output {
                write_last_message_file(&path, &rendered)?;
                println!("Exported session {sid} to {}", path.display());
            } else {
                print!("{rendered}");
            }
            Ok(())
        }
        SessionsAction::Delete { session_id } => {
            let metas = store.list_sessions().await?;
            let sid = resolve_session_id_prefix(&metas, &session_id)?;
            let path = cfg.session_dir.join(format!("{sid}.jsonl"));
            std::fs::remove_file(&path)?;
            println!("Deleted session {sid} ({})", path.display());
            Ok(())
        }
    }
}

fn handle_config_command(action: ConfigAction, cfg: &config::ResolvedConfig) {
    match action {
        ConfigAction::Show => {
            println!("{}", format_config_report(cfg));
        }
        ConfigAction::Path => {
            let global_cfg = default_global_config_path();
            let auth_file = default_auth_path(&cfg.medal_home);
            let proj_cfg = cfg.workspace_root.join(".medal.toml");
            println!("medal_home:     {}", cfg.medal_home.display());
            println!(
                "global_config:  {} (exists={})",
                global_cfg.display(),
                global_cfg.is_file()
            );
            println!(
                "auth_file:      {} (exists={})",
                auth_file.display(),
                auth_file.is_file()
            );
            println!(
                "project_config: {} (exists={}, trusted={})",
                proj_cfg.display(),
                proj_cfg.is_file(),
                cfg.trust_project_config
            );
            println!("session_dir:    {}", cfg.session_dir.display());
            println!("catalog_cache:  {}", cfg.cache_path.display());
            if cfg!(target_os = "linux") {
                println!(
                    "managed_sandbox: {}",
                    medal_sandbox::managed_bwrap_path(&cfg.medal_home).display()
                );
            }
        }
    }
}

async fn handle_sandbox_command(
    action: SandboxAction,
    cfg: &config::ResolvedConfig,
) -> Result<(), CliError> {
    match action {
        SandboxAction::Status => {
            print_sandbox_status(cfg);
            Ok(())
        }
        SandboxAction::Install {
            version,
            dir,
            repo,
            force,
        } => {
            if std::env::consts::OS == "macos" {
                if std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
                    println!(
                        "macOS uses built-in Seatbelt (/usr/bin/sandbox-exec); no extra sandbox download is required."
                    );
                } else {
                    println!(
                        "warning: /usr/bin/sandbox-exec was not found on this macOS host; no extra download is available."
                    );
                }
                return Ok(());
            }
            if std::env::consts::OS != "linux" {
                return Err(CliError::Config(format!(
                    "hosted sandbox installation is only supported on Linux (current OS: {})",
                    std::env::consts::OS
                )));
            }

            let install_dir = match dir {
                Some(raw) if raw.is_absolute() => raw,
                Some(rel) => std::env::current_dir()?.join(rel),
                None => {
                    if !cfg.medal_home.is_absolute() {
                        return Err(CliError::Config(
                            "HOME must be set to an absolute directory when --dir is omitted"
                                .to_owned(),
                        ));
                    }
                    cfg.medal_home.join("bin")
                }
            };

            let outcome =
                sandbox_install::install_hosted_bwrap(&sandbox_install::SandboxInstallOptions {
                    repo,
                    version,
                    install_dir,
                    force,
                })
                .await?;

            if outcome.reused_existing {
                println!(
                    "Linux sandbox already installed at {} (sha256={}; pass --force to reinstall)",
                    outcome.installed_path.display(),
                    outcome.sha256
                );
            } else {
                println!(
                    "Installed {} ({}) to {} (sha256={})",
                    outcome.asset_name,
                    outcome.tag,
                    outcome.installed_path.display(),
                    outcome.sha256
                );
            }

            let resolved = medal_sandbox::ResolvedBwrap {
                path: outcome.installed_path,
                source: medal_sandbox::BwrapSource::ManagedHome,
            };
            print_bwrap_health(&resolved);
            Ok(())
        }
    }
}

fn print_sandbox_status(cfg: &config::ResolvedConfig) {
    println!(
        "platform:         {} ({})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "os_sandbox:       {}",
        if cfg.sandbox_enabled {
            "enabled"
        } else {
            "disabled (--no-sandbox / config)"
        }
    );
    match std::env::consts::OS {
        "macos" => {
            #[cfg(target_os = "macos")]
            match medal_sandbox::probe_seatbelt_health(&cfg.workspace_root) {
                medal_sandbox::SeatbeltHealth::Ready { binary } => {
                    println!(
                        "backend:          macOS Seatbelt ({}, built-in)",
                        binary.display()
                    );
                    println!("health:           ready");
                }
                medal_sandbox::SeatbeltHealth::Missing => {
                    println!("backend:          macOS Seatbelt (/usr/bin/sandbox-exec, missing)");
                    println!("health:           missing");
                }
                medal_sandbox::SeatbeltHealth::NestedOrRestricted { binary, stderr } => {
                    println!(
                        "backend:          macOS Seatbelt ({}, built-in)",
                        binary.display()
                    );
                    println!("health:           nested or restricted ({stderr})");
                }
                medal_sandbox::SeatbeltHealth::ExecutionFailed { detail } => {
                    println!("backend:          macOS Seatbelt (/usr/bin/sandbox-exec, built-in)");
                    println!("health:           failed ({detail})");
                }
            }
            println!("note:             no extra download required on macOS");
        }
        "linux" => {
            match medal_sandbox::resolve_bwrap_binary() {
                Ok(Some(resolved)) => {
                    println!(
                        "backend:          {} ({})",
                        resolved.path.display(),
                        resolved.source.label()
                    );
                    print_bwrap_health(&resolved);
                }
                Ok(None) => {
                    println!("backend:          not found");
                    if matches!(std::env::consts::ARCH, "x86_64" | "aarch64") {
                        println!(
                            "hint:             run 'medal sandbox install' (no apt/sudo required) or install system bubblewrap (bwrap)"
                        );
                    } else {
                        println!(
                            "hint:             install system bubblewrap (bwrap) or set {}",
                            medal_sandbox::BWRAP_PATH_ENV
                        );
                    }
                }
                Err(err) => {
                    println!("backend:          error ({err})");
                }
            }
            if cfg.medal_home.is_absolute() {
                let managed = medal_sandbox::managed_bwrap_path(&cfg.medal_home);
                println!(
                    "managed_path:     {} (exists={})",
                    managed.display(),
                    managed.is_file()
                );
            }
        }
        other => {
            println!("backend:          unsupported platform '{other}'");
        }
    }
}

fn print_bwrap_health(resolved: &medal_sandbox::ResolvedBwrap) {
    match medal_sandbox::probe_bwrap_health(resolved) {
        medal_sandbox::BwrapHealth::Ready { version, .. } => {
            println!(
                "health:           ready ({})",
                version.as_deref().unwrap_or("unknown")
            );
        }
        medal_sandbox::BwrapHealth::UsernsRestricted {
            stderr,
            apparmor_restricted,
            ..
        } => {
            println!("health:           userns restricted ({stderr})");
            if apparmor_restricted && resolved.source != medal_sandbox::BwrapSource::System {
                println!(
                    "hint:             Ubuntu AppArmor restricts unprivileged user namespaces outside /usr/bin/bwrap; install distro bubblewrap or add an AppArmor profile for medal-bwrap"
                );
            }
        }
        medal_sandbox::BwrapHealth::ExecutionFailed { detail, .. } => {
            println!("health:           failed ({detail})");
        }
    }
}

fn print_session_table(metas: &[SessionMeta], ws_str: &str, all: bool, limit: usize) {
    let filtered: Vec<&SessionMeta> = metas
        .iter()
        .filter(|m| {
            all || m.workspace_root.is_none() || m.workspace_root.as_deref() == Some(ws_str)
        })
        .take(limit)
        .collect();
    if filtered.is_empty() {
        println!("No matching sessions for workspace '{ws_str}' (pass --all to view all)");
        return;
    }
    println!(
        "{:<38} {:<22} {:<8} TITLE",
        "SESSION_ID", "MODEL", "ENTRIES"
    );
    for meta in filtered {
        let title = meta.title.as_deref().unwrap_or("(untitled)");
        println!(
            "{:<38} {:<22} {:<8} {}",
            meta.id, meta.model, meta.entry_count, title
        );
    }
}

async fn handle_update_command(check: bool, version: String, repo: String) -> Result<(), CliError> {
    let outcome = update::run_self_update(&update::SelfUpdateOptions {
        repo,
        version,
        check_only: check,
        target_path: None,
    })
    .await?;

    match outcome {
        update::SelfUpdateOutcome::UpToDate {
            current_version,
            latest_tag,
        } => {
            println!("medal v{current_version} is already up to date ({latest_tag}).");
        }
        update::SelfUpdateOutcome::UpdateAvailable {
            current_version,
            latest_tag,
            asset_name,
        } => {
            println!(
                "Update available: v{current_version} -> {latest_tag} (asset: {asset_name}). Run 'medal update' to install."
            );
        }
        update::SelfUpdateOutcome::Updated {
            previous_version,
            new_tag,
            asset_name,
            installed_path,
            sha256,
        } => {
            println!(
                "Updated medal v{previous_version} -> {new_tag} ({asset_name}) at {} (sha256={sha256})",
                installed_path.display()
            );
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn no_color_empty_string_does_not_disable_color() {
        assert!(should_use_color(false, None, true));
        assert!(should_use_color(false, Some(OsStr::new("")), true));
        assert!(!should_use_color(false, Some(OsStr::new("1")), true));
        assert!(!should_use_color(false, Some(OsStr::new("true")), true));
        assert!(!should_use_color(true, None, true));
        assert!(!should_use_color(false, None, false));
    }

    #[test]
    fn non_tty_stdin_disables_interactive_tools_even_without_print_flag() {
        assert!(should_enable_interactive_tools(false, true));
        assert!(!should_enable_interactive_tools(false, false));
        assert!(!should_enable_interactive_tools(true, true));
        assert!(!should_enable_interactive_tools(true, false));
    }

    #[tokio::test]
    async fn run_cli_rejects_conflicting_resume_flag_and_subcommand() {
        use clap::Parser;

        let cli = Cli::parse_from(["medal", "-r", "sess-a", "resume", "sess-b"]);
        let err = Box::pin(run_cli(cli)).await.unwrap_err();
        assert!(
            err.to_string().contains("cannot combine --resume/-c"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn startup_resume_enforces_endpoint_isolation_and_keyless_local_gateway() {
        use clap::Parser;
        use medal_protocol::SessionEntry;

        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());

        // Session 1: OpenAI gpt-6.3-astra
        let sid_oai = SessionId::new();
        let root_oai = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        store.append(&sid_oai, &root_oai).await.unwrap();

        // Resuming an openai session with a third-party --base-url MUST NOT attach OPENAI_API_KEY
        // or copy ANTHROPIC_API_KEY from base_cfg.
        let cli_third_party = Cli::parse_from([
            "medal",
            "--no-sandbox",
            "--session-dir",
            dir.path().to_str().unwrap(),
            "--base-url",
            "https://third-party.example/v1",
        ]);
        let mut catalog = ModelCatalog::builtin();
        let auth = AuthStore::default();
        let env_lookup = |k: &str| match k {
            "OPENAI_API_KEY" => Some("sk-openai-secret".to_owned()),
            "ANTHROPIC_API_KEY" => Some("sk-anthropic-secret".to_owned()),
            _ => None,
        };
        let base_cfg = resolve_config_with_auth(
            &cli_third_party,
            None,
            None,
            &catalog,
            false,
            &auth,
            env_lookup,
        )
        .unwrap();
        let (resumed_oai, _, _) = apply_startup_resume_settings_with_env(
            &base_cfg,
            cli_third_party.base_url.as_deref(),
            None,
            None,
            &mut catalog,
            &auth,
            sid_oai,
            None,
            false,
            env_lookup,
        )
        .await
        .unwrap();
        assert_eq!(resumed_oai.catalog_entry.provider_id, "openai");
        assert_eq!(
            resumed_oai.base_url.as_deref(),
            Some("https://third-party.example/v1")
        );
        assert!(
            resumed_oai.api_key.is_none(),
            "OPENAI_API_KEY or base_cfg key must never leak to third-party --base-url"
        );
        assert_eq!(resumed_oai.api_key_source, config::ApiKeySource::Missing);

        // Session 2: DeepSeek deepseek-flash resumed against a keyless local gateway
        let sid_ds = SessionId::new();
        let root_ds = SessionEntry::new(
            None,
            2_000,
            EntryPayload::SessionCreated {
                model: "deepseek-flash".to_owned(),
                provider: Some("deepseek".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        store.append(&sid_ds, &root_ds).await.unwrap();

        let cli_local = Cli::parse_from([
            "medal",
            "--no-sandbox",
            "--session-dir",
            dir.path().to_str().unwrap(),
            "--base-url",
            "http://127.0.0.1:11434/v1",
        ]);
        let base_local =
            resolve_config_with_auth(&cli_local, None, None, &catalog, false, &auth, |_| None)
                .unwrap();
        let (resumed_ds, _, _) = apply_startup_resume_settings_with_env(
            &base_local,
            cli_local.base_url.as_deref(),
            None,
            None,
            &mut catalog,
            &auth,
            sid_ds,
            None,
            false,
            |_| None,
        )
        .await
        .unwrap();
        assert_eq!(resumed_ds.catalog_entry.provider_id, "deepseek");
        assert_eq!(resumed_ds.model_id, "deepseek-flash");
        assert_eq!(
            resumed_ds.base_url.as_deref(),
            Some("http://127.0.0.1:11434/v1")
        );
        assert_eq!(
            resumed_ds.api_key_source,
            config::ApiKeySource::KeylessLocalGateway
        );
        assert!(build_provider(&resumed_ds).is_ok());
    }

    #[tokio::test]
    async fn startup_resume_preserves_cli_effort_off_and_file_effort_when_restore_effort_disabled()
    {
        use clap::Parser;
        use medal_core::{ReasoningEffort, ThinkingConfig};
        use medal_protocol::SessionEntry;

        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Low)),
                policy_mode: None,
            },
        );
        store.append(&sid, &root).await.unwrap();

        let mut catalog = ModelCatalog::builtin();
        let auth = AuthStore::default();
        let env_lookup = |k: &str| (k == "OPENAI_API_KEY").then(|| "sk-oai".to_owned());

        // Case 1: `--resume <id> --effort off` must NOT be overwritten with model default Medium
        let cli_off = Cli::parse_from([
            "medal",
            "--no-sandbox",
            "--session-dir",
            dir.path().to_str().unwrap(),
            "--effort",
            "off",
        ]);
        let base_off =
            resolve_config_with_auth(&cli_off, None, None, &catalog, false, &auth, env_lookup)
                .unwrap();
        assert_eq!(base_off.thinking, ThinkingConfig::disabled());
        let (resumed_off, _, _) = apply_startup_resume_settings_with_env(
            &base_off,
            None,
            None,
            None,
            &mut catalog,
            &auth,
            sid,
            None,
            false,
            env_lookup,
        )
        .await
        .unwrap();
        assert_eq!(resumed_off.model_id, "gpt-6.3-astra");
        assert_eq!(resumed_off.thinking, ThinkingConfig::disabled());

        // Case 2: config.toml `effort = "high"` with `[resume] restore_effort = false` must keep High
        let glob = config::FileConfig {
            effort: Some("high".to_owned()),
            resume: Some(config::ResumeFileConfig {
                restore_effort: Some(false),
                ..config::ResumeFileConfig::default()
            }),
            ..config::FileConfig::default()
        };
        let cli_cfg = Cli::parse_from([
            "medal",
            "--no-sandbox",
            "--session-dir",
            dir.path().to_str().unwrap(),
        ]);
        let base_cfg = resolve_config_with_auth(
            &cli_cfg,
            Some(glob.clone()),
            None,
            &catalog,
            false,
            &auth,
            env_lookup,
        )
        .unwrap();
        assert_eq!(
            base_cfg.thinking,
            ThinkingConfig::adaptive(ReasoningEffort::High)
        );
        let (resumed_cfg, _, _) = apply_startup_resume_settings_with_env(
            &base_cfg,
            None,
            Some(&glob),
            None,
            &mut catalog,
            &auth,
            sid,
            None,
            false,
            env_lookup,
        )
        .await
        .unwrap();
        assert_eq!(resumed_cfg.model_id, "gpt-6.3-astra");
        assert_eq!(
            resumed_cfg.thinking,
            ThinkingConfig::adaptive(ReasoningEffort::High)
        );
    }
}
