//! Bind a shared branch restoration plan to production adapters.
use crate::{
    auth::AuthStore,
    client::resolve_model,
    config::{ApiKeySource, FileConfig, ResolvedConfig, build_effective_catalog_entry},
    error::CliError,
    prompt::rebuild_default_system_prompt,
    wiring::{
        SessionWiringOptions, WiredSession, build_provider_for_interactive_with_shared,
        build_provider_with_shared_client, commit_runtime_at,
    },
};
use medal_app::{
    ChangeKind,
    branch::{BranchAction, BranchPlan, BranchSettings},
    settings::PolicyConstraints,
};
use medal_core::ModelProvider;
use medal_provider::{ModelCatalog, UnconfiguredProvider};
use std::sync::Arc;

/// Terminal clients can recover missing credentials interactively. Native clients
/// require a working provider before accepting another prompt.
pub enum Host<'a> {
    Native(&'a mut SessionWiringOptions),
    Terminal {
        catalog: &'a mut ModelCatalog,
        auth: &'a AuthStore,
        global: Option<&'a FileConfig>,
        project: Option<&'a FileConfig>,
    },
}

impl std::fmt::Debug for Host<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Native(_) => "Host::Native",
            Self::Terminal { .. } => "Host::Terminal",
        })
    }
}

#[derive(Debug)]
pub struct BranchUpdate {
    /// Absent when the original provider was retained.
    pub provider_ready: Option<bool>,
    pub sandbox_before_yolo: Option<bool>,
    pub warnings: Vec<String>,
}

/// Synchronize after HEAD has moved. An unrecoverable adapter failure must never
/// leave a session processing prompts with the previous branch's provider or sandbox.
pub async fn sync(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    sandbox_before_yolo: Option<bool>,
    host: Host<'_>,
) -> Result<BranchUpdate, CliError> {
    wired.clear_file_tracker();
    match sync_inner(wired, cfg, sandbox_before_yolo, host).await {
        Ok(update) => Ok(update),
        Err(err) => {
            wired.shutdown().await;
            Err(CliError::Config(format!(
                "branch changed but adapter refresh failed; resume this session: {err}"
            )))
        }
    }
}

async fn sync_inner(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    sandbox_before_yolo: Option<bool>,
    host: Host<'_>,
) -> Result<BranchUpdate, CliError> {
    let revision = wired.checked_runtime()?.revision;
    let state = wired.handle.branch_state().await?;
    revision.check(wired.handle.runtime_state().revision)?;
    let mut plan = BranchSettings {
        model: &cfg.model_id,
        provider: &cfg.catalog_entry.provider_id,
        mode: cfg.policy_mode,
        supports_thinking: cfg.catalog_entry.capabilities.supports_thinking,
        sandbox_enabled: cfg.sandbox_enabled,
        sandbox_before_yolo,
        constraints: PolicyConstraints {
            read_only: cfg.read_only,
            sandbox_lock: cfg.security.sandbox,
            approver: &cfg.approval.provider,
        },
    }
    .plan(state)?;

    // A metadata-only rewind should not copy the credential store or model catalog.
    let mut provider_ready = None;
    if plan.needs_reconfigure() {
        provider_ready = match host {
            Host::Native(opts) => install(wired, cfg, &mut plan, opts, false, revision).await?,
            Host::Terminal {
                catalog,
                auth,
                global,
                project,
            } => {
                let mut opts = SessionWiringOptions {
                    interactive: wired.is_interactive(),
                    auto_title: wired.is_auto_title_enabled(),
                    catalog: Some(catalog.clone()),
                    auth_store: Some(auth.clone()),
                    global_cfg: global.cloned(),
                    project_cfg: project.cloned(),
                };
                let ready = install(wired, cfg, &mut plan, &mut opts, true, revision).await?;
                if let Some(updated) = opts.catalog {
                    *catalog = updated;
                }
                ready
            }
        };
    } else {
        cfg.policy_mode = plan.state.policy_mode;
        cfg.thinking = plan.state.thinking;
    }
    wired.head_entry_id = plan.state.head_entry_id;
    wired.todo_store().set(plan.state.todos);
    Ok(BranchUpdate {
        provider_ready,
        sandbox_before_yolo: plan.sandbox_before_yolo,
        warnings: plan.warnings,
    })
}

struct Target {
    cfg: ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    ready: Option<bool>,
}

async fn resolve_target(
    wired: &WiredSession,
    cfg: &ResolvedConfig,
    plan: &BranchPlan,
    opts: &mut SessionWiringOptions,
    interactive: bool,
) -> Result<Target, CliError> {
    if plan.action != BranchAction::ReplaceProvider {
        return Ok(Target {
            cfg: cfg.clone(),
            provider: wired.provider(),
            ready: None,
        });
    }
    let next = resolve_model(
        cfg,
        opts.global_cfg.as_ref(),
        opts.project_cfg.as_ref(),
        opts.catalog.get_or_insert_with(ModelCatalog::builtin),
        opts.auth_store.get_or_insert_with(AuthStore::default),
        plan.state.provider.as_deref(),
        &plan.state.model,
    )
    .await?;
    let shared = wired.reusable_http_client_for(cfg, &next);
    let (provider, ready) = if interactive {
        build_provider_for_interactive_with_shared(&next, shared)?
    } else {
        (build_provider_with_shared_client(&next, shared)?, true)
    };
    Ok(Target {
        cfg: next,
        provider,
        ready: Some(ready),
    })
}

fn placeholder(
    cfg: &ResolvedConfig,
    plan: &BranchPlan,
    catalog: &ModelCatalog,
    detail: &str,
) -> Target {
    let mut next = cfg.clone();
    next.model_id.clone_from(&plan.state.model);
    next.catalog_entry = build_effective_catalog_entry(
        catalog,
        plan.state.provider.as_deref(),
        &plan.state.model,
        None,
    );
    next.api_key = None;
    next.api_key_source = ApiKeySource::Missing;
    next.base_url = None;
    next.extra_headers.clear();
    let provider = Arc::new(UnconfiguredProvider::new(
        &next.catalog_entry.provider_id,
        &next.model_id,
        next.catalog_entry.capabilities.clone(),
        detail.to_owned(),
    ));
    Target {
        cfg: next,
        provider,
        ready: Some(false),
    }
}

async fn install(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    plan: &mut BranchPlan,
    opts: &mut SessionWiringOptions,
    interactive: bool,
    revision: medal_core::RuntimeRevision,
) -> Result<Option<bool>, CliError> {
    let target = match resolve_target(wired, cfg, plan, opts, interactive).await {
        Ok(target) => target,
        Err(err) if interactive && plan.action == BranchAction::ReplaceProvider => {
            plan.warnings.push(format!(
                "failed to initialize provider for '{}': {err}",
                plan.state.model
            ));
            placeholder(
                cfg,
                plan,
                opts.catalog.get_or_insert_with(ModelCatalog::builtin),
                &err.to_string(),
            )
        }
        Err(err) => return Err(err),
    };
    let Target {
        cfg: mut next,
        provider,
        ready,
    } = target;
    if ready == Some(false) {
        plan.warnings.push(format!(
            "rewound to model '{}/{}' without a configured provider (run /login or /model to switch)",
            next.catalog_entry.provider_id, next.model_id
        ));
    }
    next.policy_mode = plan.state.policy_mode;
    next.thinking = medal_app::resume::compatible_thinking(
        plan.state.thinking.clone(),
        next.catalog_entry.capabilities.supports_thinking,
    );
    next.sandbox_enabled = plan.sandbox_enabled;
    if plan.sandbox_changed {
        rebuild_default_system_prompt(&mut next);
    }
    commit_runtime_at(
        wired,
        cfg,
        &next,
        ChangeKind::RestoreBranch,
        provider,
        opts,
        revision,
    )
    .await?;
    *cfg = next;
    Ok(ready)
}
