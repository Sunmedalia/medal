//! CLI 辅助子命令实现：`models`、`sessions`、`config`、`sandbox`、`update`。

use medal_app::sessions::{export as session_export, history as session_history};
use medal_protocol::SessionMeta;
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;

use crate::auth::default_auth_path;
use crate::catalog_cache::sync_models_dev_cache;
use crate::cli::{
    ApproverAction, ConfigAction, ModelsAction, SandboxAction, SessionsAction, SkillsAction,
};
use crate::commands::builtin::{format_config_report, format_skill_detail, format_skills_list};
use crate::config::{self, default_global_config_path};
use crate::error::CliError;
use crate::resume::summarize_entry;
use crate::sandbox_install;
use crate::update;

pub(crate) fn handle_skills_command(
    action: SkillsAction,
    cfg: &config::ResolvedConfig,
) -> Result<(), CliError> {
    match action {
        SkillsAction::List => {
            if !cfg.load_skills {
                println!("Skills discovery is disabled (--no-skills or load_skills = false).");
            } else if cfg.skills.is_empty() {
                println!(
                    "No skills discovered (checked ~/.{{agents,claude,medal}}/skills/*/SKILL.md and repo .{{agents,claude,medal}}/skills/*/SKILL.md)."
                );
            } else {
                println!("{}", format_skills_list(&cfg.skills));
            }
            Ok(())
        }
        SkillsAction::Show { name } => {
            println!("{}", format_skill_detail(&cfg.skills, &name)?);
            Ok(())
        }
    }
}

pub(crate) async fn handle_models_command(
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

pub(crate) async fn handle_sessions_command(
    action: SessionsAction,
    cfg: &config::ResolvedConfig,
) -> Result<(), CliError> {
    let store = JsonlSessionStore::new(&cfg.session_dir);
    let ws_str = cfg.workspace_root.display().to_string();

    match action {
        SessionsAction::List { all, limit } => {
            let (total, sessions) = store
                .recent_sessions(limit, session_history::list_filter(&ws_str, all))
                .await?;
            if total == 0 {
                println!("No sessions found in {}", cfg.session_dir.display());
                return Ok(());
            }
            print_session_table(&sessions, &ws_str);
            Ok(())
        }
        SessionsAction::Show { session_id } => {
            let loaded = session_history::load_session(&store, &session_id).await?;
            let branch = loaded.active_branch()?;
            println!(
                "Session: {} | model={} | title={:?} | head={:?} | active_entries={}",
                loaded.session_id,
                loaded.state.model().unwrap_or("-"),
                loaded.state.title().unwrap_or("(untitled)"),
                loaded.state.head(),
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
            let raw_title = title.join(" ");
            let (sid, new_title) =
                session_history::rename_session_by_query(&store, &session_id, &raw_title).await?;
            println!("Renamed session {sid} -> '{new_title}'");
            Ok(())
        }
        SessionsAction::Export {
            session_id,
            output,
            json,
        } => {
            let exported =
                session_export::export_session_by_query(&store, &session_id, json).await?;
            if let Some(path) = output {
                session_export::write_export_file(&path, &exported.content)?;
                println!(
                    "Exported session {} to {}",
                    exported.session_id,
                    path.display()
                );
            } else {
                print!("{}", exported.content);
            }
            Ok(())
        }
        SessionsAction::Delete { session_id } => {
            let sid = session_history::delete_session_by_query(&store, &session_id).await?;
            println!("Deleted session {sid}");
            Ok(())
        }
    }
}

pub(crate) fn handle_config_command(action: ConfigAction, cfg: &config::ResolvedConfig) {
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

pub(crate) async fn handle_sandbox_command(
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

pub(crate) fn print_session_table(metas: &[SessionMeta], ws_str: &str) {
    if metas.is_empty() {
        println!("No matching sessions for workspace '{ws_str}' (pass --all to view all)");
        return;
    }
    println!(
        "{:<38} {:<22} {:<8} TITLE",
        "SESSION_ID", "MODEL", "ENTRIES"
    );
    for meta in metas {
        let title = meta.title.as_deref().unwrap_or("(untitled)");
        println!(
            "{:<38} {:<22} {:<8} {}",
            meta.id, meta.model, meta.entry_count, title
        );
    }
}

pub(crate) async fn handle_update_command(
    check: bool,
    version: String,
    repo: String,
) -> Result<(), CliError> {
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

fn print_approver_list(cfg: &config::ResolvedConfig, config_path: &std::path::Path) {
    let s = &cfg.approval;
    println!("Active approver:  {}", s.label());
    println!("Config file:      {}", config_path.display());
    println!(
        "Policy:           timeout={}s, on_timeout={:?}, on_error={:?}, on_escalate={:?}, on_restricted={:?}",
        s.timeout_secs, s.on_timeout, s.on_error, s.on_escalate, s.on_restricted
    );
    if s.providers.is_empty() {
        println!("Profiles:         (none; run 'medal approver schema' to add one)");
    } else {
        println!("Profiles:");
        for (name, reviewer) in &s.providers {
            let marker = if s.provider == *name { "*" } else { " " };
            println!("  {marker} {name:<18} {}", reviewer.description());
        }
    }
}

fn require_writable_approver_config(
    cfg: &config::ResolvedConfig,
    config_path: &std::path::Path,
) -> Result<(), CliError> {
    if cfg.explicit_config_path.is_none() && !config_path.is_absolute() {
        return Err(CliError::Config(
            "editing global approver settings requires an absolute HOME (or pass --config <path>)"
                .into(),
        ));
    }
    Ok(())
}

pub(crate) async fn handle_approver_command(
    action: ApproverAction,
    cfg: &config::ResolvedConfig,
    catalog: &ModelCatalog,
) -> Result<(), CliError> {
    let config_path = cfg
        .explicit_config_path
        .clone()
        .unwrap_or_else(default_global_config_path);
    match action {
        ApproverAction::List => {
            print_approver_list(cfg, &config_path);
            Ok(())
        }
        ApproverAction::Schema => {
            print!("{}", crate::reviewer::approver_schema_text(&config_path));
            Ok(())
        }
        ApproverAction::Add {
            name,
            command,
            args,
            pass_env,
            instructions_file,
            set_default,
            dry_run,
        } => {
            let profile = crate::reviewer::build_validated_cli_profile(
                cfg,
                &name,
                command,
                args,
                pass_env,
                instructions_file,
            )?;
            if dry_run {
                print!(
                    "{}",
                    config::render_approver_config("", &name, Some(&profile), set_default)?
                );
                return Ok(());
            }
            require_writable_approver_config(cfg, &config_path)?;
            config::upsert_approver_profile(&config_path, &name, Some(&profile), set_default)?;
            println!(
                "Saved approver '{name}' ({}) to {}{}",
                profile.description(),
                config_path.display(),
                if set_default {
                    " and set as default"
                } else {
                    ""
                }
            );
            println!("Verify with: medal approver test {name}");
            Ok(())
        }
        ApproverAction::Test {
            name,
            command,
            args,
            pass_env,
            instructions_file,
        } => {
            if let Some(cmd) = command {
                let label = name.as_deref().unwrap_or("candidate");
                let (resp, latency_ms) = crate::reviewer::dry_run_test_cli_verbose(
                    cfg,
                    label,
                    &cmd,
                    &args,
                    &pass_env,
                    instructions_file.as_deref(),
                )
                .await?;
                println!(
                    "OK · {} · {:?} ({latency_ms}ms) {}",
                    cmd.display(),
                    resp.decision,
                    resp.reason
                );
                return Ok(());
            }
            let target = name.unwrap_or_else(|| cfg.approval.provider.clone());
            let summary = crate::reviewer::dry_run_saved_verbose(cfg, catalog, &target).await?;
            println!("OK · {summary}");
            Ok(())
        }
        ApproverAction::Remove { name } => {
            crate::reviewer::validate_profile_name(&name)?;
            require_writable_approver_config(cfg, &config_path)?;
            if config::remove_approver_profile(&config_path, &name)? {
                println!("Removed approver '{name}' from {}", config_path.display());
            } else {
                println!(
                    "Approver '{name}' was not found in {}",
                    config_path.display()
                );
            }
            Ok(())
        }
    }
}
