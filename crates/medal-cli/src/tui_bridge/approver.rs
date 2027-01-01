//! Reviewer selection is separate from the worker model and its credentials.
use super::{BridgeCtx, current_terminal_width, slash::emit_slash_notice};
use crate::{controller::SessionController, error::CliError, reviewer::Reviewer, tui_ops};
use medal_protocol::PolicyMode;
use medal_tui::{QuickSelectItem, QuickSelectOverlayState, TuiEvent};

const MEDAL: &str = "tui-medal";

fn choices(ctrl: &SessionController) -> QuickSelectOverlayState {
    let cfg = &ctrl.cfg.approval;
    let locked = !ctrl.cfg.sandbox_enabled
        || matches!(
            ctrl.policy_mode,
            PolicyMode::Yolo | PolicyMode::BypassApprovals
        );
    let medal_desc = cfg.providers.get(MEDAL).map_or_else(
        || "Choose a separate reviewer".to_owned(),
        Reviewer::description,
    );
    let mut items = vec![
        QuickSelectItem {
            label: "Human".into(),
            description: "Ask the operator".into(),
            value: ":use human".into(),
            is_active: cfg.provider == "human",
            locked: false,
        },
        QuickSelectItem {
            label: "Medal model ▸".into(),
            description: if locked {
                "Requires sandbox + standard or auto-edit".into()
            } else {
                medal_desc
            },
            value: format!(":pick {MEDAL}"),
            is_active: cfg.provider == MEDAL,
            locked,
        },
    ];
    for (name, profile) in &cfg.providers {
        if name == "human" || (name == MEDAL && *name == cfg.provider) {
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

fn medal_model_choices(ctrl: &SessionController) -> Result<TuiEvent, CliError> {
    let models: Vec<(String, String)> = tui_ops::collect_model_options_with_auth(ctrl)
        .into_iter()
        .filter(|m| m.auth_ready)
        .map(|m| (m.provider_id, m.model_id))
        .collect();
    if models.is_empty() {
        return Err(CliError::Config(
            "No configured models. Use /login first.".into(),
        ));
    }
    let current = ctrl.cfg.approval.providers.get(&ctrl.cfg.approval.provider);
    let items = models
        .into_iter()
        .map(|(provider, model)| {
            let is_active = matches!(
                current,
                Some(Reviewer::Agent {
                    provider: p,
                    model: m,
                    ..
                }) if p == &provider && m == &model
            );
            QuickSelectItem {
                value: format!(":set {MEDAL} {provider} {model}"),
                label: model,
                description: provider,
                is_active,
                locked: false,
            }
        })
        .collect();
    Ok(TuiEvent::OpenApproverModels {
        title: "Medal · Approval model".into(),
        items,
    })
}

fn medal_profile(
    ctrl: &SessionController,
    provider: &str,
    model: &str,
) -> Result<Reviewer, CliError> {
    let previous = ctrl.cfg.approval.providers.get(MEDAL);
    match previous {
        None | Some(Reviewer::Agent { .. }) => Ok(Reviewer::Agent {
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
            "Cannot overwrite a different reviewer at '{MEDAL}'"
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
            let event = medal_model_choices(&ctx.ctrl)?;
            ctx.state.apply_tui_event(event, width);
            return Ok(());
        }
        [":set", MEDAL, provider, model] => {
            (MEDAL, Some(medal_profile(&ctx.ctrl, provider, model)?))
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
