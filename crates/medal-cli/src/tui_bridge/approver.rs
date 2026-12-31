//! Reviewer selection is separate from the worker model and its credentials.
use super::{BridgeCtx, current_terminal_width, slash::emit_slash_notice};
use crate::{
    controller::SessionController,
    error::CliError,
    reviewer::{Reviewer, claude, codex, pi},
    tui_ops,
};
use medal_protocol::PolicyMode;
use medal_tui::{QuickSelectItem, QuickSelectOverlayState, TuiEvent};

const CLAUDE: &str = "tui-claude";
const CODEX: &str = "tui-codex";
const PI: &str = "tui-pi";
const MEDAL: &str = "tui-medal";

struct ManagedSource {
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    title: &'static str,
}

const MANAGED_SOURCES: &[ManagedSource] = &[
    ManagedSource {
        key: MEDAL,
        label: "Medal model",
        hint: "Choose a separate reviewer",
        title: "Medal",
    },
    ManagedSource {
        key: PI,
        label: "Pi model",
        hint: "Choose from pi --list-models",
        title: "Pi",
    },
    ManagedSource {
        key: CODEX,
        label: "Codex model",
        hint: "Choose from codex debug models",
        title: "Codex",
    },
    ManagedSource {
        key: CLAUDE,
        label: "Claude Code",
        hint: "Choose haiku / sonnet / opus",
        title: "Claude",
    },
];

fn managed_source(key: &str) -> Option<&'static ManagedSource> {
    MANAGED_SOURCES.iter().find(|s| s.key == key)
}

fn choices(ctrl: &SessionController) -> QuickSelectOverlayState {
    let cfg = &ctrl.cfg.approval;
    let locked = !ctrl.cfg.sandbox_enabled
        || matches!(
            ctrl.policy_mode,
            PolicyMode::Yolo | PolicyMode::BypassApprovals
        );
    let mut items = vec![QuickSelectItem {
        label: "Human".into(),
        description: "Ask the operator".into(),
        value: ":use human".into(),
        is_active: cfg.provider == "human",
        locked: false,
    }];
    for src in MANAGED_SOURCES {
        let description = cfg
            .providers
            .get(src.key)
            .map_or_else(|| src.hint.to_owned(), Reviewer::description);
        items.push(QuickSelectItem {
            label: format!("{} ▸", src.label),
            description: if locked {
                "Requires sandbox + standard or auto-edit".into()
            } else {
                description
            },
            value: format!(":pick {}", src.key),
            is_active: cfg.provider == src.key,
            locked,
        });
    }
    for (name, profile) in &cfg.providers {
        if name == "human" || (managed_source(name).is_some() && *name == cfg.provider) {
            continue;
        }
        items.push(QuickSelectItem {
            value: format!(":use {name}"),
            label: name.clone(),
            description: profile.description(),
            is_active: cfg.provider == *name,
            locked,
        });
    }
    QuickSelectOverlayState::new(
        if ctrl.cfg.ephemeral {
            "Approver · this session"
        } else {
            "Approver · save as default"
        },
        "approver",
        items,
    )
}

fn cli_path<'a>(ctrl: &'a SessionController, source: &str) -> Option<&'a std::path::Path> {
    match (source, ctrl.cfg.approval.providers.get(source)) {
        (PI, Some(Reviewer::Pi { command, .. }))
        | (CODEX, Some(Reviewer::Codex { command, .. }))
        | (CLAUDE, Some(Reviewer::Claude { command, .. })) => command.as_deref(),
        _ => None,
    }
}

fn build_model_choices_event(
    ctrl: &SessionController,
    source: &str,
    models: Vec<(String, String)>,
) -> Result<TuiEvent, CliError> {
    let title = managed_source(source)
        .ok_or_else(|| CliError::Config("unknown approval source".into()))?
        .title;
    if models.is_empty() {
        return Err(CliError::Config(
            "No configured models. Use /login first.".into(),
        ));
    }
    let current = ctrl.cfg.approval.providers.get(&ctrl.cfg.approval.provider);
    let items = models
        .into_iter()
        .map(|(provider, model)| {
            let is_active = match (source, current) {
                (CLAUDE, Some(Reviewer::Claude { model: m, .. }))
                | (CODEX, Some(Reviewer::Codex { model: m, .. })) => m == &model,
                (
                    PI,
                    Some(Reviewer::Pi {
                        provider: p,
                        model: m,
                        ..
                    }),
                )
                | (
                    MEDAL,
                    Some(Reviewer::Agent {
                        provider: p,
                        model: m,
                        ..
                    }),
                ) => p == &provider && m == &model,
                _ => false,
            };
            QuickSelectItem {
                value: format!(":set {source} {provider} {model}"),
                label: model,
                description: provider,
                is_active,
                locked: false,
            }
        })
        .collect();
    Ok(TuiEvent::OpenApproverModels {
        title: format!("{title} · Approval model"),
        items,
    })
}

fn spawn_external_models_lookup(ctx: &mut BridgeCtx, source: &str) -> Result<(), CliError> {
    let label = managed_source(source)
        .ok_or_else(|| CliError::Config("unknown approval source".into()))?
        .title;
    let width = current_terminal_width(&ctx.terminal);
    ctx.approver_lookup_id = ctx.approver_lookup_id.wrapping_add(1);
    let request_id = ctx.approver_lookup_id;
    let cfg = ctx.ctrl.cfg.clone();
    let command = cli_path(&ctx.ctrl, source).map(std::path::Path::to_path_buf);
    let source_owned = source.to_owned();
    let tx = ctx.bg_tx.clone();
    ctx.state.apply_tui_event(
        TuiEvent::BackgroundActivity(Some(format!("Loading {label} models..."))),
        width,
    );
    tokio::spawn(async move {
        let res = match source_owned.as_str() {
            CODEX => codex::models(&cfg, command.as_deref()).await,
            PI => pi::models(&cfg, command.as_deref()).await,
            _ => Err(CliError::Config("unknown approval source".into())),
        }
        .map_err(|e| e.to_string());
        let _ = tx
            .send(tui_ops::BackgroundResult::ApproverModelsLoaded {
                request_id,
                source: source_owned,
                result: res,
            })
            .await;
    });
    Ok(())
}

pub(crate) fn finish_models_lookup(
    ctx: &mut BridgeCtx,
    request_id: u64,
    source: &str,
    result: Result<Vec<(String, String)>, String>,
) {
    if request_id != ctx.approver_lookup_id {
        return;
    }
    let width = current_terminal_width(&ctx.terminal);
    ctx.state
        .apply_tui_event(TuiEvent::BackgroundActivity(None), width);
    match result {
        Ok(models) => {
            if ctx.state.is_busy() || ctx.state.compacting || ctx.state.overlay.is_some() {
                return;
            }
            match build_model_choices_event(&ctx.ctrl, source, models) {
                Ok(event) => ctx.state.apply_tui_event(event, width),
                Err(err) => emit_slash_notice(ctx, err.to_string(), true),
            }
        }
        Err(err) => emit_slash_notice(ctx, err, true),
    }
}

fn profile(
    ctrl: &SessionController,
    source: &str,
    provider: &str,
    model: &str,
) -> Result<Reviewer, CliError> {
    let previous = ctrl.cfg.approval.providers.get(source);
    match (source, previous) {
        (CLAUDE, None | Some(Reviewer::Claude { .. })) if provider == "claude" => {
            Ok(Reviewer::Claude {
                command: Some(claude::executable(&ctrl.cfg, cli_path(ctrl, CLAUDE))?),
                model: model.to_owned(),
            })
        }
        (CODEX, None | Some(Reviewer::Codex { .. })) if provider == "codex" => {
            Ok(Reviewer::Codex {
                command: Some(codex::executable(&ctrl.cfg, cli_path(ctrl, CODEX))?),
                model: model.to_owned(),
            })
        }
        (PI, None | Some(Reviewer::Pi { .. })) => Ok(Reviewer::Pi {
            command: Some(pi::executable(&ctrl.cfg, cli_path(ctrl, PI))?),
            provider: provider.to_owned(),
            model: model.to_owned(),
        }),
        (MEDAL, None | Some(Reviewer::Agent { .. })) => Ok(Reviewer::Agent {
            provider: provider.to_owned(),
            model: model.to_owned(),
            instructions_file: match previous {
                Some(Reviewer::Agent {
                    instructions_file, ..
                }) => instructions_file.clone(),
                _ => None,
            },
        }),
        _ => Err(CliError::Config(format!(
            "Cannot overwrite a different reviewer at '{source}'"
        ))),
    }
}

async fn select(ctx: &mut BridgeCtx, args: &str) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.state.is_busy() || ctx.state.compacting {
        return Err(CliError::Config("Change reviewer between turns".into()));
    }
    let parts = args.splitn(4, ' ').collect::<Vec<_>>();
    let (name, choice) = match parts.as_slice() {
        [""] => {
            ctx.state
                .apply_tui_event(TuiEvent::OpenQuickSelect(choices(&ctx.ctrl)), width);
            return Ok(());
        }
        [":pick", MEDAL] => {
            let models = tui_ops::collect_model_options_with_auth(&ctx.ctrl)
                .into_iter()
                .filter(|m| m.auth_ready)
                .map(|m| (m.provider_id, m.model_id))
                .collect();
            let event = build_model_choices_event(&ctx.ctrl, MEDAL, models)?;
            ctx.state.apply_tui_event(event, width);
            return Ok(());
        }
        [":pick", CLAUDE] => {
            let event = build_model_choices_event(&ctx.ctrl, CLAUDE, claude::models())?;
            ctx.state.apply_tui_event(event, width);
            return Ok(());
        }
        [":pick", source @ (CODEX | PI)] => {
            spawn_external_models_lookup(ctx, source)?;
            return Ok(());
        }
        [":pick", _] => return Err(CliError::Config("unknown approval source".into())),
        [":set", source, provider, model] => {
            (*source, Some(profile(&ctx.ctrl, source, provider, model)?))
        }
        [":use", name] => (*name, None),
        _ => return Err(CliError::Config("Invalid approver selection".into())),
    };
    let result = ctx.ctrl.set_default_approver(name, choice).await;
    let current = &ctx.ctrl.cfg.approval.provider;
    ctx.state.session.approver = (current != "human").then(|| current.clone());
    result?;
    let scope = if ctx.ctrl.cfg.ephemeral {
        "session"
    } else {
        "saved"
    };
    let label = ctx.ctrl.cfg.approval.label();
    emit_slash_notice(ctx, format!("Approver ({scope}): {label}"), false);
    Ok(())
}

pub(super) async fn open(ctx: &mut BridgeCtx, args: &str) {
    if let Err(err) = select(ctx, args).await {
        emit_slash_notice(ctx, err.to_string(), true);
    }
}
