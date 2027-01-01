//! Stage adapters in isolation. Only publish them after the idle actor accepts the change.
use super::{
    SessionWiringOptions, WiredSession, build_coding_registry_and_compactor_with_shared,
    build_policy_engine, build_provider_for_interactive_with_shared,
    build_provider_with_shared_client, build_runtime_config, build_sandbox_with_spill,
    skill_records_from_skills,
};
use crate::{config::ResolvedConfig, error::CliError, prompt::rebuild_default_system_prompt};
use medal_app::{ChangeKind, RuntimeServices, auth::AuthStore};
use medal_core::ModelProvider;
use medal_protocol::AgentEvent;
use medal_provider::build_shared_http_client;
use medal_tools::SkillStore;
use std::sync::Arc;

/// How to obtain the provider for an update. Only interactive clients can recover via login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderUpdate {
    Keep,
    RequireConfigured,
    AllowPlaceholder,
}

#[derive(Debug)]
pub struct RuntimeChange {
    next: ResolvedConfig,
    kind: ChangeKind,
    provider: ProviderUpdate,
    refresh_prompt: bool,
    write: Option<medal_core::RuntimeWrite>,
}

#[derive(Debug)]
pub struct AppliedChange {
    pub events: Vec<AgentEvent>,
    /// Absent when the active provider was retained.
    pub provider_ready: Option<bool>,
}

impl RuntimeChange {
    pub fn new(next: ResolvedConfig, kind: ChangeKind, provider: ProviderUpdate) -> Self {
        Self {
            next,
            kind,
            provider,
            refresh_prompt: false,
            write: None,
        }
    }

    #[must_use]
    pub fn with_write(mut self, write: medal_core::RuntimeWrite) -> Self {
        self.write = Some(write);
        self
    }

    /// Replace even a saved resume prompt with the newly composed memory and skills.
    #[must_use]
    pub const fn with_prompt_refresh(mut self) -> Self {
        self.refresh_prompt = true;
        self
    }

    pub async fn apply(
        self,
        wired: &mut WiredSession,
        current: &mut ResolvedConfig,
        opts: &SessionWiringOptions,
    ) -> Result<AppliedChange, CliError> {
        self.apply_with_reviewer_auth(wired, current, opts, None)
            .await
    }

    // Only explicit credential edits override the reviewer's independent disk lookup.
    pub(crate) async fn apply_with_reviewer_auth(
        mut self,
        wired: &mut WiredSession,
        current: &mut ResolvedConfig,
        opts: &SessionWiringOptions,
        reviewer_auth: Option<&AuthStore>,
    ) -> Result<AppliedChange, CliError> {
        if current
            .security
            .sandbox
            .is_some_and(|locked| locked != self.next.sandbox_enabled)
        {
            return Err(CliError::Config("sandbox is locked by CLI options".into()));
        }
        if self.kind == ChangeKind::SelectModel && self.provider != ProviderUpdate::Keep {
            self.next.explicit_cli_model = false;
            self.next.explicit_cli_provider = false;
        }
        let pool = pool_for(wired, current, &self.next);
        let (provider, provider_ready) = match self.provider {
            ProviderUpdate::Keep => (wired.provider(), None),
            ProviderUpdate::RequireConfigured => (
                build_provider_with_shared_client(&self.next, pool.clone())?,
                Some(true),
            ),
            ProviderUpdate::AllowPlaceholder => {
                let (provider, ready) =
                    build_provider_for_interactive_with_shared(&self.next, pool.clone())?;
                (provider, Some(ready))
            }
        };
        let refresh = self.refresh_prompt || refresh_sandbox_prompt(current, &mut self.next);
        let events = commit(
            wired,
            current,
            &self.next,
            self.kind,
            provider,
            opts,
            pool,
            refresh,
            self.write,
            reviewer_auth,
        )
        .await?;
        *current = self.next;
        Ok(AppliedChange {
            events,
            provider_ready,
        })
    }
}

pub(crate) fn refresh_sandbox_prompt(current: &ResolvedConfig, next: &mut ResolvedConfig) -> bool {
    (current.sandbox_enabled != next.sandbox_enabled
        || current.sandbox_prefs != next.sandbox_prefs
        || current.read_only != next.read_only)
        && rebuild_default_system_prompt(next)
}

fn pool_for(
    wired: &WiredSession,
    prev: &ResolvedConfig,
    next: &ResolvedConfig,
) -> Option<reqwest::Client> {
    wired.reusable_http_client_for(prev, next).or_else(|| {
        build_shared_http_client(&next.http_client_config(), next.base_url.as_deref()).ok()
    })
}

/// Compatibility entry point for callers supplying an already resolved provider.
pub async fn commit_runtime(
    wired: &mut WiredSession,
    prev_cfg: &ResolvedConfig,
    next_cfg: &ResolvedConfig,
    kind: ChangeKind,
    provider: Arc<dyn ModelProvider>,
    opts: &SessionWiringOptions,
) -> Result<Vec<AgentEvent>, CliError> {
    let pool = pool_for(wired, prev_cfg, next_cfg);
    commit(
        wired, prev_cfg, next_cfg, kind, provider, opts, pool, false, None, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn commit(
    wired: &mut WiredSession,
    prev: &ResolvedConfig,
    next: &ResolvedConfig,
    kind: ChangeKind,
    provider: Arc<dyn ModelProvider>,
    opts: &SessionWiringOptions,
    pool: Option<reqwest::Client>,
    refresh: bool,
    write: Option<medal_core::RuntimeWrite>,
    reviewer_auth: Option<&AuthStore>,
) -> Result<Vec<AgentEvent>, CliError> {
    let spill = wired.spill_dir_path();
    let update_reviewer = next.approval != prev.approval
        || (next.approval.provider != "human"
            && (kind == ChangeKind::Reload
                || next.sandbox_prefs != prev.sandbox_prefs
                || next.read_only != prev.read_only
                || next.sandbox_enabled != prev.sandbox_enabled));
    let reviewer = if update_reviewer {
        Some(crate::reviewer::build_with_auth(
            next,
            opts.catalog.as_ref(),
            &next.approval.provider,
            reviewer_auth,
        )?)
    } else {
        None
    };
    let sandbox = build_sandbox_with_spill(next, spill)?;
    let policy = build_policy_engine(next);
    let skills = if next.load_skills == prev.load_skills && next.skills == prev.skills {
        wired.skill_store()
    } else {
        let records = if next.load_skills {
            skill_records_from_skills(&next.skills)
        } else {
            Vec::new()
        };
        Arc::new(SkillStore::with_records(records))
    };
    let (registry, compactor) = build_coding_registry_and_compactor_with_shared(
        next,
        &provider,
        &sandbox,
        &policy,
        spill,
        wired.bg_shells(),
        wired.file_tracker(),
        wired.todo_store(),
        Arc::clone(&skills),
        pool.clone(),
        opts,
    )
    .await?;
    let runtime = build_runtime_config(next, spill, wired.is_interactive());
    let services = RuntimeServices {
        provider: Arc::clone(&provider),
        compactor,
        registry,
        sandbox,
        policy,
        reviewer,
    };
    let prompt =
        (refresh || prev.system_prompt != next.system_prompt).then(|| next.system_prompt.clone());
    let events = services
        .apply_with_write(&wired.handle, &runtime, kind, prompt, write)
        .await?;
    wired.provider = provider;
    wired.shared_http_client = pool;
    wired.load_skill_registered = next.load_skills && skills.has_model_skills();
    wired.skill_store = skills;
    wired.applied_external_skill_roots = next.external_skill_roots();
    wired
        .file_tracker
        .set_require_read_before_edit(next.strict_read_before_edit);
    Ok(events)
}
