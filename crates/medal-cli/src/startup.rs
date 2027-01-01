//! CLI 主启动流程、配置层加载、网关探测与无头模式回合执行。

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Read};

use medal_app::sessions::resume::PreparedResume;
use medal_protocol::{ContentBlock, PolicyMode};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};

use crate::auth::{AuthStore, default_auth_path, load_auth_store_lenient};
use crate::catalog_cache::{
    default_catalog_cache_path, default_medal_home, load_catalog_with_diagnostic,
};
use crate::cli::{
    ApproverAction, Cli, CliCommand, ConfigAction, ModelsAction, OutputFormatArg, SandboxAction,
    SessionsAction, SkillsAction,
};
use crate::commands::builtin::prepare_review_prompt;
use crate::commands::discover_custom_commands;
use crate::config::{
    self, default_global_config_path, load_project_config_with_trust, load_toml_file,
    load_toml_file_lenient, resolve_config_with_auth,
};
use crate::doctor::{StartupIssue, collect_diagnostics_async, format_diagnostics_report};
use crate::error::CliError;
use crate::input::expand_at_mentions;
use crate::output::{HeadlessSink, write_last_message_file};
use crate::render::{TerminalRenderer, Theme};
use crate::repl::{ApprovalHandler, run_oneshot_blocks, run_oneshot_blocks_with_sink, run_repl};
use crate::resume::{
    apply_startup_resume_settings, handle_resume_subcommand, resolve_initial_resume_id,
};
use crate::subcommands::{
    handle_approver_command, handle_config_command, handle_models_command, handle_sandbox_command,
    handle_sessions_command, handle_skills_command, handle_update_command,
};
use crate::tui_bridge::run_tui_session;
use crate::wiring::{
    SessionWiringOptions, build_provider, build_provider_for_interactive,
    spawn_wired_session_prepared, spawn_wired_session_with_options,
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
        mut startup_issues,
    } = load_config_layers_with_issues(&cli, lenient)?;
    if project_trusted && cli.config.is_none() {
        cli.trust_project_config = true;
    }
    let session_dir =
        config::resolve_session_dir(&(&cli).into(), global_cfg.as_ref(), project_cfg.as_ref());

    if matches!(
        cli.command,
        Some(
            CliCommand::Sessions { .. }
                | CliCommand::Approver { .. }
                | CliCommand::Models { .. }
                | CliCommand::Sandbox { .. }
                | CliCommand::Update { .. }
        )
    ) {
        cli.no_memory = true;
        cli.no_skills = true;
    }
    let (mut resolved, mut catalog) = resolve_with_gateway(
        &cli,
        global_cfg.clone(),
        project_cfg.clone(),
        &auth_store,
        use_color,
        &mut startup_issues,
    )
    .await?;
    resolved.explicit_cli_trust_project_config = explicit_cli_trust_project_config;
    if matches!(cli.command, Some(CliCommand::Review { .. })) {
        resolved.read_only = true;
        resolved.policy_mode = PolicyMode::Plan;
        resolved.explicit_cli_mode = true;
        // 避免 `medal --yolo review` 或配置文件 `policy_mode = "yolo"` 导致只读 review 运行在 NoopSandbox 上
        if resolved.security.sandbox != Some(false) {
            resolved.sandbox_enabled = true;
        }
    }

    let resume_id = if matches!(cli.command, Some(CliCommand::Resume { .. })) {
        None
    } else {
        resolve_initial_resume_id(&cli, &session_dir).await?
    };
    if cli.fork.is_some()
        && resume_id.is_none()
        && cli.is_session_execution()
        && !matches!(cli.command, Some(CliCommand::Resume { .. }))
    {
        return Err(CliError::Config(
            "--fork requires --resume <session_id> or -c/--continue".to_owned(),
        ));
    }
    let mut prepared_resume: Option<PreparedResume> = None;
    let mut startup_resume_warnings: Vec<String> = Vec::new();
    if let Some(sid) = resume_id
        && cli.is_session_execution()
    {
        let allow_auth_fallback = !cli.print && cli.command.is_none();
        let (resumed_cfg, prepared, warnings) = apply_startup_resume_settings(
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
        prepared_resume = Some(prepared);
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
        Some(CliCommand::Approver { action }) => {
            handle_approver_command(action.unwrap_or(ApproverAction::List), &resolved, &catalog)
                .await
        }
        Some(CliCommand::Skills { action }) => {
            handle_skills_command(action.unwrap_or(SkillsAction::List), &resolved)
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
                    prepared_resume,
                    blocks,
                    auto_approve,
                    &wiring_opts,
                )
                .await;
            }
            let provider = build_provider(&resolved)?;
            let wired = match prepared_resume {
                Some(prepared) => {
                    spawn_wired_session_prepared(&resolved, provider, prepared, &wiring_opts)
                        .await?
                }
                None => {
                    spawn_wired_session_with_options(&resolved, provider, None, None, &wiring_opts)
                        .await?
                }
            };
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
            run_oneshot_blocks(blocks, wired, &mut renderer, approval).await?;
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
                prepared_resume,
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
                prepared_resume,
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
                    prepared_resume,
                    blocks,
                    false,
                    &wiring_opts,
                )
                .await
            } else {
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
                    let wired = match prepared_resume {
                        Some(prepared) => {
                            spawn_wired_session_prepared(
                                &resolved,
                                provider,
                                prepared,
                                &wiring_opts,
                            )
                            .await?
                        }
                        None => {
                            spawn_wired_session_with_options(
                                &resolved,
                                provider,
                                None,
                                None,
                                &wiring_opts,
                            )
                            .await?
                        }
                    };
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
                    let wired = match prepared_resume {
                        Some(prepared) => {
                            spawn_wired_session_prepared(
                                &resolved,
                                provider,
                                prepared,
                                &wiring_opts,
                            )
                            .await?
                        }
                        None => {
                            spawn_wired_session_with_options(
                                &resolved,
                                provider,
                                None,
                                None,
                                &wiring_opts,
                            )
                            .await?
                        }
                    };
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

pub(crate) async fn execute_headless_turn(
    cli: &Cli,
    resolved: &config::ResolvedConfig,
    prepared_resume: Option<PreparedResume>,
    prompt_blocks: Vec<ContentBlock>,
    auto_approve: bool,
    wiring_opts: &SessionWiringOptions,
) -> Result<(), CliError> {
    let provider = build_provider(resolved)?;
    let wired = match prepared_resume {
        Some(prepared) => {
            spawn_wired_session_prepared(resolved, provider, prepared, wiring_opts).await?
        }
        None => {
            spawn_wired_session_with_options(resolved, provider, None, None, wiring_opts).await?
        }
    };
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
    crate::repl::ensure_completed(stop)?;
    if let Some(out_path) = &cli.output_last_message {
        write_last_message_file(out_path, &last_text)?;
    }
    Ok(())
}

pub(crate) fn make_wiring_options(
    interactive: bool,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
) -> SessionWiringOptions {
    SessionWiringOptions {
        interactive,
        auto_title: interactive,
        catalog: Some(catalog.clone()),
        auth_store: Some(auth_store.clone()),
        global_cfg: global_cfg.cloned(),
        project_cfg: project_cfg.cloned(),
    }
}

pub(crate) fn resolve_headless_prompt(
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

fn needs_cached_catalog(cli: &Cli) -> bool {
    match &cli.command {
        Some(CliCommand::Approver { action }) => {
            matches!(action, Some(ApproverAction::Test { command: None, .. }))
        }
        Some(
            CliCommand::Sessions { .. }
            | CliCommand::Skills { .. }
            | CliCommand::Sandbox { .. }
            | CliCommand::Update { .. }
            | CliCommand::Config {
                action: Some(ConfigAction::Path),
            }
            | CliCommand::Models {
                action: Some(ModelsAction::Sync),
            },
        ) => false,
        _ => true,
    }
}

async fn resolve_with_gateway(
    cli: &Cli,
    global: Option<config::FileConfig>,
    project: Option<config::FileConfig>,
    auth_store: &AuthStore,
    use_color: bool,
    issues: &mut Vec<StartupIssue>,
) -> Result<(config::ResolvedConfig, ModelCatalog), CliError> {
    let cache_path = default_catalog_cache_path();
    let mut catalog = if needs_cached_catalog(cli) && cache_path.is_absolute() {
        let (catalog, error) = load_catalog_with_diagnostic(&cache_path);
        if let Some(error) = error {
            issues.push(StartupIssue::CorruptedCatalogCache {
                path: cache_path,
                error,
            });
        }
        catalog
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
    if cli.is_session_execution()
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn local_commands_skip_the_catalog_but_model_tests_and_sessions_keep_it() {
        for args in [
            vec!["medal", "sessions", "list"],
            vec!["medal", "approver", "schema"],
            vec!["medal", "approver", "list"],
            vec!["medal", "approver", "test", "--command", "candidate"],
        ] {
            assert!(!needs_cached_catalog(&Cli::parse_from(args)));
        }
        for args in [
            vec!["medal", "models", "list"],
            vec!["medal", "approver", "test", "guardian"],
            vec!["medal", "doctor"],
            vec!["medal", "-p", "hello"],
        ] {
            assert!(needs_cached_catalog(&Cli::parse_from(args)));
        }
    }
}
