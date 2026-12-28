//! `medal` CLI 组合根（Layer 4）：串联配置加载、`models.dev` 目录、运行时装配与终端交互。

pub mod catalog_cache;
pub mod cli;
pub mod config;
pub mod error;
pub mod render;
pub mod repl;
pub mod wiring;

use std::io::{self, IsTerminal};

use medal_core::{SessionState, SessionStore};
use medal_protocol::{EntryId, EntryPayload, SessionId, StopReason};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
use medal_store::JsonlSessionStore;

use crate::catalog_cache::{
    default_catalog_cache_path, load_merged_catalog, sync_models_dev_cache,
};
use crate::cli::{Cli, CliCommand, ModelsAction, SessionsAction};
use crate::config::{default_global_config_path, load_toml_file, resolve_config};
use crate::error::CliError;
use crate::render::{TerminalRenderer, Theme};
use crate::repl::{ApprovalHandler, run_oneshot, run_repl};
use crate::wiring::{build_provider, spawn_wired_session};

/// CLI 应用统一主入口，供二进制 `main.rs` 与集成测试调用。
pub async fn run_cli(mut cli: Cli) -> Result<(), CliError> {
    let use_color =
        !cli.no_color && std::env::var_os("NO_COLOR").is_none() && io::stdout().is_terminal();

    let (global_cfg, project_cfg) = if let Some(explicit_path) = &cli.config {
        let loaded = load_toml_file(explicit_path)?.ok_or_else(|| {
            CliError::Config(format!(
                "config file '{}' not found",
                explicit_path.display()
            ))
        })?;
        (None, Some(loaded))
    } else {
        // HOME 缺失时默认目录会落到当前工作区，不能将其中的文件当成全局配置。
        let global_path = default_global_config_path();
        let glob = if global_path.is_absolute() {
            load_toml_file(&global_path)?
        } else {
            None
        };
        let proj = if cli.trust_project_config {
            load_toml_file(&cli.workspace.join(".medal.toml"))?
        } else {
            None
        };
        (glob, proj)
    };

    // 先确定恢复所用模型，再一次性解析 Provider、密钥、价格和预算。
    let resume_id = parse_optional_id::<SessionId>(cli.resume.as_deref(), "session_id")?;
    if let Some(sid) = resume_id
        && cli.model.is_none()
        && matches!(cli.command, None | Some(CliCommand::Run { .. }))
    {
        let dir = config::resolve_session_dir(&cli, global_cfg.as_ref(), project_cfg.as_ref());
        let entries = JsonlSessionStore::new(dir).load_entries(&sid).await?;
        let Some(EntryPayload::SessionCreated { model, .. }) = entries.first().map(|e| &e.payload)
        else {
            return Err(CliError::Config(format!(
                "missing session root for '{sid}'"
            )));
        };
        cli.model = Some(model.clone());
    }
    let (resolved, catalog) =
        resolve_with_gateway(&cli, global_cfg, project_cfg, use_color).await?;

    match cli.command {
        Some(CliCommand::Models { action }) => {
            handle_models_command(
                action.unwrap_or(ModelsAction::List { provider: None }),
                &resolved,
                &catalog,
            )
            .await
        }
        Some(CliCommand::Sessions { action }) => {
            handle_sessions_command(action.unwrap_or(SessionsAction::List), &resolved).await
        }
        Some(CliCommand::Run {
            prompt,
            auto_approve,
        }) => {
            let fork_id = parse_optional_id::<EntryId>(cli.fork.as_deref(), "entry_id")?;
            let provider = build_provider(&resolved)?;
            let wired = spawn_wired_session(&resolved, provider, resume_id, fork_id).await?;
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
            let stop = run_oneshot(prompt.join(" "), wired, &mut renderer, approval).await?;
            if stop == StopReason::Cancelled {
                return Err(CliError::Interrupted);
            }
            Ok(())
        }
        None => {
            let fork_id = parse_optional_id::<EntryId>(cli.fork.as_deref(), "entry_id")?;
            let provider = build_provider(&resolved)?;
            let wired = spawn_wired_session(&resolved, provider, resume_id, fork_id).await?;
            run_repl(&resolved, wired).await
        }
    }
}

async fn resolve_with_gateway(
    cli: &Cli,
    global: Option<config::FileConfig>,
    project: Option<config::FileConfig>,
    use_color: bool,
) -> Result<(config::ResolvedConfig, ModelCatalog), CliError> {
    let cache_path = default_catalog_cache_path();
    let mut catalog = if cache_path.is_absolute() {
        load_merged_catalog(&cache_path)
    } else {
        ModelCatalog::builtin()
    };
    let resolve = |catalog: &ModelCatalog| {
        resolve_config(
            cli,
            global.clone(),
            project.clone(),
            catalog,
            use_color,
            |name| std::env::var(name).ok(),
        )
    };
    let mut cfg = resolve(&catalog)?;
    let entry = &cfg.catalog_entry;
    let needs_model = match cli.command {
        Some(
            CliCommand::Sessions { .. }
            | CliCommand::Models {
                action: Some(ModelsAction::Sync),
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
        // 仅在本次调用中补全未知模型，再应用用户显式设置的能力和单步生成限制。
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
    }
}

async fn handle_sessions_command(
    action: SessionsAction,
    cfg: &config::ResolvedConfig,
) -> Result<(), CliError> {
    let store = JsonlSessionStore::new(&cfg.session_dir);
    match action {
        SessionsAction::List => {
            let sessions = store.list_sessions().await?;
            if sessions.is_empty() {
                println!("No sessions found in {}", cfg.session_dir.display());
                return Ok(());
            }
            println!(
                "{:<38} {:<22} {:<8} TITLE",
                "SESSION_ID", "MODEL", "ENTRIES"
            );
            for meta in sessions {
                let title = meta.title.as_deref().unwrap_or("(untitled)");
                println!(
                    "{:<38} {:<22} {:<8} {}",
                    meta.id, meta.model, meta.entry_count, title
                );
            }
            Ok(())
        }
        SessionsAction::Show { session_id } => {
            let sid: SessionId = session_id.parse().map_err(|err| {
                CliError::Parse(format!("invalid session_id '{session_id}': {err}"))
            })?;
            let entries = store.load_entries(&sid).await?;
            let state = SessionState::from_entries(sid, entries)?;
            let branch = state.active_branch()?;
            println!(
                "Session: {sid} | model={} | head={:?} | active_entries={}",
                state.model().unwrap_or("-"),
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
    }
}

fn parse_optional_id<T>(raw: Option<&str>, label: &str) -> Result<Option<T>, CliError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match raw {
        Some(s) => s
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|err| CliError::Parse(format!("invalid {label} '{s}': {err}"))),
        None => Ok(None),
    }
}

fn summarize_entry(payload: &EntryPayload) -> String {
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
        EntryPayload::PolicyModeChanged { previous, current } => {
            format!("PolicyModeChanged({previous:?} -> {current:?})")
        }
        EntryPayload::ApprovalRecorded {
            tool_name,
            decision,
            ..
        } => format!("ApprovalRecorded({tool_name}: {decision:?})"),
        _ => "OtherEntry".to_owned(),
    }
}
