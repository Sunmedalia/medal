//! Assemble a replacement without publishing it to the client until Core is ready.
use crate::{
    auth::AuthStore,
    client::Launch,
    config::ResolvedConfig,
    error::CliError,
    resume::{Fallback, ResumeContext, launch_overrides, sandbox_baseline},
    wiring::{
        WiredSession, build_provider, build_provider_for_interactive_with_shared,
        spawn_session_switch, spawn_wired_session_with_options,
    },
};
use medal_app::{resume::PreparedSwitch, session::SessionChange};
use medal_protocol::{EntryId, PolicyMode, SessionId, ThinkingConfig};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;

/// Interactive switches use the launch defaults for old logs and can recover
/// credentials via login. A fresh session inherits the currently selected settings.
#[derive(Debug)]
pub struct TerminalSwitch<'a> {
    pub current: &'a WiredSession,
    pub current_config: &'a ResolvedConfig,
    pub provider_ready: bool,
    pub sandbox_before_yolo: Option<bool>,
    pub baseline_mode: PolicyMode,
    pub baseline_thinking: &'a ThinkingConfig,
}

#[derive(Debug)]
pub struct ReadySession {
    pub change: SessionChange,
    pub wired: WiredSession,
    pub launch: Launch,
    pub provider_ready: bool,
    pub sandbox_before_yolo: Option<bool>,
    pub warnings: Vec<String>,
}

impl TerminalSwitch<'_> {
    /// The candidate is owned here until Core acknowledges readiness.
    pub async fn open(
        self,
        mut launch: Launch,
        target: Option<(SessionId, Option<EntryId>)>,
    ) -> Result<ReadySession, CliError> {
        let cfg = &mut launch.config;
        let sandbox = self.sandbox_before_yolo.unwrap_or_else(|| {
            sandbox_baseline(
                self.current_config,
                launch.options.global_cfg.as_ref(),
                launch.options.project_cfg.as_ref(),
            )
        });
        if target.is_some() {
            cfg.policy_mode = self.baseline_mode;
            cfg.thinking.clone_from(self.baseline_thinking);
        }
        cfg.explicit_cli_model = false;
        cfg.explicit_cli_provider = false;
        cfg.explicit_cli_effort = false;
        cfg.explicit_cli_mode = false;
        open(
            launch,
            Some((self.current, self.current_config)),
            target,
            sandbox,
            Fallback::Interactive {
                provider_ready: self.provider_ready,
            },
        )
        .await
    }
}

pub(crate) async fn open(
    mut launch: Launch,
    current: Option<(&WiredSession, &ResolvedConfig)>,
    target: Option<(SessionId, Option<EntryId>)>,
    sandbox: bool,
    fallback: Fallback,
) -> Result<ReadySession, CliError> {
    let opts = &mut launch.options;
    let cfg = &mut launch.config;
    let current_id = current.map(|(wired, _)| wired.session_id);
    let change = SessionChange::plan(current_id, target.map(|(id, _)| id));
    if let (SessionChange::Reload(_), Some((_, old))) = (change, current) {
        validate_reload(old, cfg)?;
    }
    let mut warnings = Vec::new();
    let mut sandbox_before_yolo = (cfg.policy_mode == PolicyMode::Yolo).then_some(sandbox);
    let interactive = matches!(fallback, Fallback::Interactive { .. });
    let prepared = if let Some((id, fork)) = target {
        if cfg.ephemeral {
            return Err(CliError::Config(
                "ephemeral clients cannot resume a disk session".into(),
            ));
        }
        let prepared = PreparedSwitch::prepare(
            &JsonlSessionStore::new(&cfg.session_dir),
            current_id,
            id,
            fork,
            &cfg.resume,
            launch_overrides(cfg, sandbox),
        )
        .await?;
        let base_url = if interactive {
            None
        } else {
            cfg.cli_base_url.as_deref()
        };
        let context = ResumeContext {
            base_cfg: cfg,
            cli_base_url: base_url,
            global_cfg: opts.global_cfg.as_ref(),
            project_cfg: opts.project_cfg.as_ref(),
            catalog: opts.catalog.get_or_insert_with(ModelCatalog::builtin),
            auth_store: opts.auth_store.get_or_insert_with(AuthStore::default),
            sandbox,
            fallback,
        };
        let (resolved, notices, saved_sandbox) = context
            .resolve(prepared.state(), prepared.settings(), |key| {
                std::env::var(key).ok()
            })
            .await?;
        *cfg = resolved;
        warnings = notices;
        sandbox_before_yolo = saved_sandbox;
        Some(prepared)
    } else {
        None
    };
    let (provider, provider_ready) = match launch.provider.take() {
        Some(provider) => (provider, true),
        None if interactive => {
            let shared = current.and_then(|(wired, old)| wired.reusable_http_client_for(old, cfg));
            build_provider_for_interactive_with_shared(cfg, shared)?
        }
        None => (build_provider(cfg)?, true),
    };
    let wired = match prepared {
        Some(prepared) => {
            spawn_session_switch(
                cfg,
                provider,
                current.map(|(wired, _)| wired),
                prepared,
                opts,
            )
            .await?
        }
        None => spawn_wired_session_with_options(cfg, provider, None, None, opts).await?,
    };
    Ok(ReadySession {
        change,
        wired,
        launch,
        provider_ready,
        sandbox_before_yolo,
        warnings,
    })
}

fn validate_reload(old: &ResolvedConfig, new: &ResolvedConfig) -> Result<(), CliError> {
    if old.ephemeral
        || old.session_dir != new.session_dir
        || old.workspace_root != new.workspace_root
    {
        return Err(CliError::Config(
            "reload requires the same persistent session directory and workspace".into(),
        ));
    }
    if (old.read_only && !new.read_only)
        || (old.security.sandbox == Some(true) && new.security.sandbox != Some(true))
    {
        return Err(CliError::Config(
            "reload cannot relax launch restrictions".into(),
        ));
    }
    Ok(())
}
