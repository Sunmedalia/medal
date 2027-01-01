use crate::commands::CommandAction;
use crate::commands::CommandExecContext;
use crate::commands::SandboxPolicyUpdate;
use crate::commands::YoloCommand;
use crate::config::ResolvedConfig;
use crate::config::parse_policy_mode;
use crate::config::parse_thinking_spec;
use crate::error::CliError;
use crate::render::CommandSink;
use crate::render::format_policy_mode;
use medal_protocol::AgentEvent;
use medal_protocol::PolicyMode;
use std::fmt::Write as _;

pub(super) async fn handle_model_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let Some(spec) = arg else {
        let snap = ctx.handle.status().await?;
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

pub(super) async fn handle_effort_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(raw) = arg else {
        let snap = ctx.handle.status().await?;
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

pub(super) fn handle_mode_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let Some(raw) = arg else {
        ctx.renderer.write_notice(&format!(
            "current policy mode: {} (options: standard | plan | auto-edit | auto | yolo; OS sandbox={})",
            format_policy_mode(*ctx.policy_mode),
            if ctx.cfg.sandbox_enabled { "on" } else { "off" }
        ))?;
        return Ok(CommandAction::Continue);
    };
    let target = parse_policy_mode(raw)?;
    Ok(CommandAction::SetPolicyMode(target))
}

pub(super) fn handle_yolo_cmd(arg: Option<&str>) -> Result<CommandAction, CliError> {
    let cmd = match arg.map(str::to_ascii_lowercase).as_deref() {
        None | Some("toggle") => YoloCommand::Toggle,
        Some("on" | "enable" | "true" | "1") => YoloCommand::On,
        Some("off" | "disable" | "false" | "0") => YoloCommand::Off,
        Some("status" | "show") => YoloCommand::Status,
        Some(other) => {
            return Err(CliError::Parse(format!(
                "unknown /yolo option '{other}'; expected on, off, or status"
            )));
        }
    };
    Ok(CommandAction::Yolo(cmd))
}

pub(super) fn handle_plan_cmd<S: CommandSink>(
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
            Ok(CommandAction::SetPolicyMode(restore))
        }
        Some(task) => {
            // 模式切入由 SessionController::execute_slash 经 set_policy_mode_live 完成，
            // 确保从 YOLO 进入 `/plan <task>` 时同步热恢复 OS 沙箱！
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
                Ok(CommandAction::SetPolicyMode(restore))
            } else {
                Ok(CommandAction::SetPolicyMode(PolicyMode::Plan))
            }
        }
    }
}

pub(super) async fn handle_permissions_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if let Some(raw) = arg {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("").to_ascii_lowercase();
        let rest = parts.next().map_or("", str::trim);
        match sub.as_str() {
            "reset" | "clear" => {
                let cleared_count = ctx.handle.clear_approvals_confirmed().await?;
                ctx.renderer
                    .render_event(&AgentEvent::SessionApprovalsCleared { cleared_count })?;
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

    let snap = ctx.handle.tool_policy().await?;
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

pub(crate) use medal_app::permissions::parse_add_permission_rule;

pub(super) fn handle_sandbox_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if let Some(raw) = arg {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("").to_ascii_lowercase();
        let rest = parts.next().map_or("", str::trim);
        match sub.as_str() {
            "" | "status" | "show" => {}
            "git-write" | "git_write" => {
                let enabled = match rest.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "yes" => true,
                    "off" | "false" | "0" | "no" => false,
                    _ => {
                        return Err(CliError::Parse(
                            "usage: /sandbox git-write <on|off>".to_owned(),
                        ));
                    }
                };
                return Ok(CommandAction::UpdateSandboxPolicy(
                    SandboxPolicyUpdate::SetGitWrite(enabled),
                ));
            }
            "allow-write" | "allow_write" => {
                if rest.is_empty() {
                    return Err(CliError::Parse(
                        "usage: /sandbox allow-write <path>".to_owned(),
                    ));
                }
                return Ok(CommandAction::UpdateSandboxPolicy(
                    SandboxPolicyUpdate::AllowWrite(std::path::PathBuf::from(rest)),
                ));
            }
            "allow-read" | "allow_read" => {
                if rest.is_empty() {
                    return Err(CliError::Parse(
                        "usage: /sandbox allow-read <path>".to_owned(),
                    ));
                }
                return Ok(CommandAction::UpdateSandboxPolicy(
                    SandboxPolicyUpdate::AllowRead(std::path::PathBuf::from(rest)),
                ));
            }
            "allow-socket" | "allow_socket" => {
                if rest.is_empty() {
                    return Err(CliError::Parse(
                        "usage: /sandbox allow-socket <path> (e.g. /var/run/docker.sock)"
                            .to_owned(),
                    ));
                }
                return Ok(CommandAction::UpdateSandboxPolicy(
                    SandboxPolicyUpdate::AllowSocket(std::path::PathBuf::from(rest)),
                ));
            }
            "reset" => {
                return Ok(CommandAction::UpdateSandboxPolicy(
                    SandboxPolicyUpdate::Reset,
                ));
            }
            other => {
                return Err(CliError::Parse(format!(
                    "unknown /sandbox subcommand '{other}'; expected status, git-write, allow-write, allow-read, allow-socket, or reset"
                )));
            }
        }
    }

    let report = format_sandbox_report(ctx.cfg);
    ctx.renderer.write_plain(&report)?;
    Ok(CommandAction::Continue)
}

/// 格式化当前会话生效的 OS 沙箱边界报告（供 `/sandbox` 展示）。
pub fn format_sandbox_report(cfg: &ResolvedConfig) -> String {
    let backend = if !cfg.sandbox_enabled {
        "disabled (NoopSandbox · path guard only)"
    } else if cfg.read_only {
        match std::env::consts::OS {
            "macos" => "enabled (macOS Seatbelt · read-only locked)",
            "linux" => "enabled (Linux Bubblewrap/Landlock · read-only locked)",
            "windows" => "enabled (WindowsSandbox · read-only locked)",
            _ => "enabled (read-only locked)",
        }
    } else {
        match std::env::consts::OS {
            "macos" => "enabled (macOS Seatbelt)",
            "linux" => "enabled (Linux Bubblewrap/Landlock)",
            "windows" => "enabled (WindowsSandbox)",
            _ => "enabled",
        }
    };
    let fmt_paths = |paths: &[std::path::PathBuf]| -> String {
        if paths.is_empty() {
            "(none)".to_owned()
        } else {
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    let fmt_strs = |items: &[String]| -> String {
        if items.is_empty() {
            "(none)".to_owned()
        } else {
            items.join(", ")
        }
    };

    let mut out = String::from("Effective OS sandbox boundaries:\n");
    let _ = writeln!(out, "  status:            {backend}");
    let _ = writeln!(out, "  workspace_root:    {}", cfg.workspace_root.display());
    let _ = writeln!(
        out,
        "  git_write:         {} (hooks/config always read-only)",
        cfg.sandbox_prefs.allow_git_write && !cfg.read_only
    );
    let _ = writeln!(
        out,
        "  network_default:   {}",
        if !cfg.sandbox_prefs.allowed_domains.is_empty() {
            format!(
                "allowlist proxy ({})",
                fmt_strs(&cfg.sandbox_prefs.allowed_domains)
            )
        } else if cfg.sandbox_prefs.allow_loopback {
            "off (loopback allowed; per-command allow_network=true asks approval)".to_owned()
        } else {
            "off (per-command allow_network=true asks approval)".to_owned()
        }
    );
    let _ = writeln!(
        out,
        "  dev_caches:        {}",
        cfg.sandbox_prefs.include_dev_caches && !cfg.read_only
    );
    let _ = writeln!(
        out,
        "  scrub_secrets:     {}",
        cfg.sandbox_prefs.scrub_secrets
    );
    let _ = writeln!(
        out,
        "  extra_writable:    {}",
        fmt_paths(&cfg.sandbox_prefs.extra_writable_paths)
    );
    let _ = writeln!(
        out,
        "  allow_read_paths:  {}",
        fmt_paths(&cfg.sandbox_prefs.allow_read_paths)
    );
    let _ = writeln!(
        out,
        "  allow_sockets:     {}",
        fmt_paths(&cfg.sandbox_prefs.allow_unix_sockets)
    );
    let _ = writeln!(
        out,
        "  per_cmd_bypass:    {}",
        if cfg.read_only {
            "disabled (--sandbox read-only)"
        } else {
            "allowed with explicit [OUTSIDE SANDBOX] approval"
        }
    );
    out.push_str(
        "Tip: /sandbox git-write on|off | allow-write <path> | allow-read <path> | allow-socket <path> | reset",
    );
    out
}

pub(super) fn handle_models_slash_cmd<S: CommandSink>(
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

pub(super) fn handle_config_slash_cmd<S: CommandSink>(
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

pub(super) fn handle_fullscreen_cmd(arg: Option<&str>) -> Result<CommandAction, CliError> {
    match arg.map(str::to_ascii_lowercase).as_deref() {
        None | Some("toggle") => Ok(CommandAction::SetFullscreen(None)),
        Some("on" | "true" | "1") => Ok(CommandAction::SetFullscreen(Some(true))),
        Some("off" | "false" | "0") => Ok(CommandAction::SetFullscreen(Some(false))),
        Some(other) => Err(CliError::Parse(format!(
            "unknown /fullscreen option '{other}'; expected on, off, or toggle"
        ))),
    }
}

pub(super) fn handle_statusbar_cmd<S: CommandSink>(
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
#[allow(clippy::too_many_lines)]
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
    for (label, list) in [
        (
            "sandbox_writable:  ",
            &cfg.sandbox_prefs.extra_writable_paths,
        ),
        ("sandbox_allow_read:", &cfg.sandbox_prefs.allow_read_paths),
        ("sandbox_sockets:   ", &cfg.sandbox_prefs.allow_unix_sockets),
    ] {
        if !list.is_empty() {
            let paths: Vec<String> = list.iter().map(|p| p.display().to_string()).collect();
            let _ = writeln!(out, "  {label} {}", paths.join(", "));
        }
    }
    if !cfg.sandbox_prefs.allowed_domains.is_empty() {
        let _ = writeln!(
            out,
            "  sandbox_domains:    {}",
            cfg.sandbox_prefs.allowed_domains.join(", ")
        );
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
    let _ = writeln!(
        out,
        "  skills:             {} discovered (enabled={})",
        cfg.skills.len(),
        cfg.load_skills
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

pub(super) async fn handle_approver<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if let Some(raw) = arg {
        let mut parts = raw.split_whitespace();
        if parts.next() == Some("test") {
            let target = parts
                .next()
                .unwrap_or(ctx.cfg.approval.provider.as_str())
                .to_owned();
            if parts.next().is_some() {
                return Err(CliError::Config("Usage: /approver test [name]".into()));
            }
            let summary =
                crate::reviewer::dry_run_saved_verbose(ctx.cfg, ctx.catalog, &target).await?;
            ctx.renderer
                .write_notice(&format!("Approver test '{target}' · {summary}"))?;
            return Ok(CommandAction::Continue);
        }
        let reviewer = crate::reviewer::build(ctx.cfg, Some(ctx.catalog), raw)?;
        ctx.handle.set_reviewer(reviewer).await?;
        raw.clone_into(&mut ctx.cfg.approval.provider);
        ctx.cfg.explicit_cli_approver = None;
    }
    let settings = &ctx.cfg.approval;
    let names = std::iter::once("human")
        .chain(settings.providers.keys().map(String::as_str))
        .collect::<Vec<_>>()
        .join(", ");
    ctx.renderer.write_notice(&format!(
        "Approver: {} · timeout {}s · available: {names} (tip: /approver test <name>)",
        settings.provider, settings.timeout_secs
    ))?;
    Ok(CommandAction::Continue)
}

pub(super) async fn show_approvals<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let entries = ctx.handle.active_branch().await?;
    let mut count = 0;
    let mut usage = medal_protocol::TokenUsage::default();
    let mut out = String::new();
    for entry in entries.iter().rev() {
        if let medal_protocol::EntryPayload::ApprovalRecorded {
            tool_name,
            decision,
            review,
            ..
        } = &entry.payload
        {
            let source = review.as_ref().map_or_else(
                || "operator".to_owned(),
                |audit| {
                    usage.accumulate(&audit.usage);
                    audit.to_string()
                },
            );
            let result = if matches!(decision, medal_protocol::ApprovalDecision::Deny { .. }) {
                "denied"
            } else {
                "approved"
            };
            if !out.is_empty() {
                out.push('\n');
            }
            let _ = write!(out, "{tool_name} · {result} · {source}");
            count += 1;
            if count == 50 {
                break;
            }
        }
    }
    if !out.is_empty() {
        ctx.renderer.write_plain(&out)?;
    }
    ctx.renderer.write_notice(&format!(
        "{count} recent approvals · reviewer tokens: {} in, {} out",
        usage.input_tokens, usage.output_tokens
    ))?;
    Ok(CommandAction::Continue)
}
