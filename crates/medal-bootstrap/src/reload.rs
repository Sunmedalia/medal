//! Shared disk configuration reload, project trust persistence, and live context refresh.

use std::path::Path;

pub use medal_app::reload::{ContextRefreshReport, ReloadReport, StartupIssue};
use medal_app::{
    ChangeKind,
    auth::{AuthStore, load_auth_store_lenient},
    reload::{clamp_trusted_project_mode, resolve_reloaded_approver},
    trust::{
        default_trusted_projects_path, record_project_config_trust_at,
        revoke_project_config_trust_at,
    },
};
use medal_core::{ReasoningEffort, ThinkingConfig, ThinkingMode};
use medal_protocol::PolicyMode;
use medal_provider::ModelCatalog;

use crate::{
    catalog_cache::load_merged_catalog,
    config::{
        FileConfig, ResolvedConfig, ResumeConfig, SandboxPreferences, TuiPreferences,
        load_project_config_with_trust, load_toml_file, load_toml_file_lenient,
        parse_thinking_spec, resolve_live_target,
    },
    error::CliError,
    wiring::{ProviderUpdate, RuntimeChange, SessionWiringOptions, WiredSession},
};

/// How a disk reload resolves the live `ModelProvider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadProviderPolicy {
    /// Interactive terminal: degrade to a placeholder provider when credentials are missing.
    AllowPlaceholder,
    /// Strict native host: require a working provider for the reloaded target.
    RequireConfigured,
    /// Native host with a caller-injected custom provider: retain it across disk reloads.
    KeepInjected,
}

/// Inputs for a single disk reload attempt.
#[derive(Debug)]
pub struct ReloadRequest<'a> {
    pub global_config_path: &'a Path,
    pub auth_path: &'a Path,
    pub trust_project: Option<bool>,
    pub live_policy_mode: PolicyMode,
    pub live_thinking: &'a ThinkingConfig,
    pub yolo_confirmed: bool,
    pub baseline_thinking: &'a ThinkingConfig,
    pub pending_memory_reload: Option<bool>,
    pub provider_policy: ReloadProviderPolicy,
}

/// Committed disk-reload snapshot returned only after Core accepts the runtime change.
#[derive(Debug)]
pub struct ReloadedState {
    pub global_cfg: Option<FileConfig>,
    pub project_cfg: Option<FileConfig>,
    pub auth_store: AuthStore,
    pub catalog: ModelCatalog,
    pub baseline_policy_mode: PolicyMode,
    pub baseline_thinking: ThinkingConfig,
    pub trust_changed: bool,
    pub provider_ready: Option<bool>,
    pub report: ReloadReport,
}

enum PendingTrustWrite {
    None,
    Record(Vec<u8>),
    Revoke,
}

struct DiskInputs {
    glob: Option<FileConfig>,
    has_glob_err: bool,
    auth: AuthStore,
    next_proj: Option<FileConfig>,
    next_trust: bool,
    next_explicit_cli_trust: bool,
    trust_write: PendingTrustWrite,
    issues: Vec<StartupIssue>,
}

/// Build the default merged model catalog from the on-disk cache path when absolute.
pub fn default_reload_catalog(cfg: &ResolvedConfig) -> ModelCatalog {
    if cfg.cache_path.is_absolute() {
        load_merged_catalog(&cfg.cache_path)
    } else {
        ModelCatalog::builtin()
    }
}

/// Reload global config, `auth.json`, optional trusted `.medal.toml`, memory files and skills.
///
/// Project trust files (`trusted_projects.json`) are updated only after Core commits the change.
pub async fn reload_from_disk(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    catalog_base: &ModelCatalog,
    request: ReloadRequest<'_>,
    build_catalog: impl FnOnce(&ResolvedConfig, &AuthStore) -> ModelCatalog,
) -> Result<ReloadedState, CliError> {
    let live = wired.handle.ordered_runtime_state().await?;
    // A lost model/credential acknowledgement can leave the host pointing at a
    // replaced (possibly revoked) provider. Resolve the actor's target from disk.
    let replaced = wired.provider_was_replaced(&live);
    let target = if replaced {
        Some(wired.handle.branch_state().await?)
    } else {
        None
    };
    let request = ReloadRequest {
        live_policy_mode: live.policy_mode,
        live_thinking: &live.thinking,
        ..request
    };
    let disk = load_disk_inputs(cfg, &request)?;
    let (next_cfg, baseline_mode, baseline_thinking, trust_changed) =
        build_candidate_config(cfg, catalog_base, &disk, &request, target.as_ref())?;

    let candidate_catalog = build_catalog(&next_cfg, &disk.auth);
    let candidate_opts = SessionWiringOptions {
        interactive: wired.is_interactive(),
        auto_title: wired.is_auto_title_enabled(),
        catalog: Some(candidate_catalog.clone()),
        auth_store: Some(disk.auth.clone()),
        global_cfg: disk.glob.clone(),
        project_cfg: disk.next_proj.clone(),
    };
    let provider_update = if replaced {
        ProviderUpdate::AllowPlaceholder
    } else {
        select_provider_update(request.provider_policy)
    };
    let change = RuntimeChange::new(next_cfg, ChangeKind::Reload, provider_update)
        .with_prompt_refresh()
        .recover_from_disk(live.revision);
    let applied = Box::pin(change.apply(wired, cfg, &candidate_opts)).await?;

    persist_project_trust(cfg, &disk.trust_write);

    let report = ReloadReport {
        trust_project: disk.next_trust,
        memory_files: cfg.memory_files.len(),
        skills: cfg.skills.len(),
        warnings: cfg.config_warnings.clone(),
        issues: disk.issues,
    };
    Ok(ReloadedState {
        global_cfg: disk.glob,
        project_cfg: disk.next_proj,
        auth_store: disk.auth,
        catalog: candidate_catalog,
        baseline_policy_mode: baseline_mode,
        baseline_thinking,
        trust_changed,
        provider_ready: applied.provider_ready,
        report,
    })
}

/// Build a candidate config with refreshed memory files and skills without mutating `current`.
pub fn prepare_context_refresh(
    current: &ResolvedConfig,
    policy_mode: PolicyMode,
    load_project_memory: bool,
) -> ResolvedConfig {
    let mut next = current.clone();
    next.load_project_memory = load_project_memory;
    next.policy_mode = policy_mode;
    crate::prompt::refresh_context(&mut next);
    next
}

/// Commit a prepared context refresh to Core. Uses the prompt-only fast path when skills
/// did not change, or installs sandbox, tool registry and prompt together via `RuntimeChange`.
pub async fn apply_context_refresh(
    wired: &mut WiredSession,
    current: &mut ResolvedConfig,
    next: ResolvedConfig,
    opts: &SessionWiringOptions,
) -> Result<ContextRefreshReport, CliError> {
    let live = wired.checked_runtime()?;
    let mut next = next;
    next.policy_mode = live.policy_mode;
    next.thinking = live.thinking;
    let memory_files = next.memory_files.len();
    let skills = next.skills.len();
    if next.skills == current.skills {
        let receipt = wired
            .handle
            .update_system_prompt_checked(next.system_prompt.clone(), Some(live.revision))
            .await?;
        wired.acknowledge_adapters(receipt.revision);
        *current = next;
    } else {
        let change = RuntimeChange::new(next, ChangeKind::RestoreBranch, ProviderUpdate::Keep)
            .with_prompt_refresh()
            .at_revision(live.revision);
        Box::pin(change.apply(wired, current, opts)).await?;
    }
    Ok(ContextRefreshReport {
        memory_files,
        skills,
        applied_live: true,
    })
}

fn load_disk_inputs(
    cfg: &ResolvedConfig,
    request: &ReloadRequest<'_>,
) -> Result<DiskInputs, CliError> {
    let mut issues = Vec::new();
    let (glob, glob_err) =
        if cfg.explicit_config_path.is_none() && request.global_config_path.is_absolute() {
            load_toml_file_lenient(request.global_config_path)
        } else {
            (None, None)
        };
    let has_glob_err = glob_err.is_some();
    if let Some(error) = glob_err {
        issues.push(StartupIssue::InvalidGlobalConfig {
            path: request.global_config_path.to_path_buf(),
            error,
        });
    }
    let (auth, auth_err) = load_auth_store_lenient(request.auth_path);
    if let Some(error) = auth_err {
        issues.push(StartupIssue::InvalidAuthFile {
            path: request.auth_path.to_path_buf(),
            error,
        });
    }
    if cfg.cache_path.is_absolute()
        && cfg.cache_path.is_file()
        && crate::catalog_cache::validate_cached_catalog(&cfg.cache_path).is_some()
    {
        issues.push(StartupIssue::CorruptedCatalogCache {
            path: cfg.cache_path.clone(),
            error: "invalid models.dev cache JSON".to_owned(),
        });
    }

    let mut next_explicit_cli_trust = cfg.explicit_cli_trust_project_config;
    let mut trust_write = PendingTrustWrite::None;
    let (next_proj, next_trust) = if let Some(explicit_path) = cfg.explicit_config_path.as_deref() {
        if request.trust_project == Some(true) || cfg.trust_project_config {
            return Err(CliError::Config(
                "cannot trust workspace config with --config".into(),
            ));
        }
        let loaded = load_toml_file(explicit_path)?.ok_or_else(|| {
            CliError::Config(format!(
                "explicit config '{}' is missing",
                explicit_path.display()
            ))
        })?;
        (Some(loaded), false)
    } else {
        match request.trust_project {
            Some(true) => {
                // 先解析与校验，待运行时确认提交后再落盘 trusted_projects.json。
                let proj_path = cfg.workspace_root.join(".medal.toml");
                if let Ok(bytes) = std::fs::read(&proj_path) {
                    trust_write = PendingTrustWrite::Record(bytes);
                }
                load_project_config_with_trust(&cfg.workspace_root, &cfg.medal_home, true, false)?
            }
            Some(false) => {
                next_explicit_cli_trust = false;
                trust_write = PendingTrustWrite::Revoke;
                (None, false)
            }
            None => load_project_config_with_trust(
                &cfg.workspace_root,
                &cfg.medal_home,
                cfg.explicit_cli_trust_project_config,
                false,
            )?,
        }
    };

    Ok(DiskInputs {
        glob,
        has_glob_err,
        auth,
        next_proj,
        next_trust,
        next_explicit_cli_trust,
        trust_write,
        issues,
    })
}

fn build_candidate_config(
    cfg: &ResolvedConfig,
    catalog_base: &ModelCatalog,
    disk: &DiskInputs,
    request: &ReloadRequest<'_>,
    target: Option<&medal_core::BranchState>,
) -> Result<(ResolvedConfig, PolicyMode, ThinkingConfig, bool), CliError> {
    let mut current = cfg.clone();
    current.policy_mode = request.live_policy_mode;
    current.thinking = request.live_thinking.clone();
    current.trust_project_config = disk.next_trust;
    current.explicit_cli_trust_project_config = disk.next_explicit_cli_trust;

    let mut next_cfg = resolve_live_target(
        &current,
        disk.glob.as_ref(),
        disk.next_proj.as_ref(),
        catalog_base,
        target.map_or(Some(current.catalog_entry.provider_id.as_str()), |t| {
            t.provider.as_deref()
        }),
        target.map_or(current.catalog_entry.model_id.as_str(), |t| {
            t.model.as_str()
        }),
        current.thinking.effort,
        &disk.auth,
        |k| std::env::var(k).ok(),
    )?;
    if current.thinking.mode == ThinkingMode::Disabled {
        next_cfg.thinking = ThinkingConfig::disabled();
    }

    let empty = FileConfig::default();
    let g = disk.glob.as_ref().unwrap_or(&empty);
    let p = disk.next_proj.as_ref().unwrap_or(&empty);
    let (mode, rules) = current.security.policy(p, g)?;
    next_cfg.policy_rules = rules;

    let mut config_warnings = disk
        .glob
        .as_ref()
        .map(|cfg_g| cfg_g.unknown_key_warnings.clone())
        .unwrap_or_default();
    if let Some(cfg_p) = disk.next_proj.as_ref() {
        config_warnings.extend(cfg_p.unknown_key_warnings.iter().cloned());
    }

    let trust_changed = disk.next_trust != cfg.trust_project_config;
    if trust_changed {
        let (clamped, warning) = clamp_trusted_project_mode(
            mode,
            request.yolo_confirmed,
            current.security.sandbox == Some(true),
        );
        next_cfg.policy_mode = clamped;
        if let Some(warn) = warning {
            config_warnings.push(warn);
        }
    }

    apply_guardrails_and_preferences(&mut next_cfg, &current, p, g);
    let baseline_thinking =
        resolve_baseline_thinking(&current, &next_cfg, request.baseline_thinking, p, g)?;
    resolve_reloaded_approval(
        cfg,
        &mut next_cfg,
        p,
        g,
        disk.has_glob_err,
        &mut config_warnings,
    )?;

    next_cfg.config_warnings = config_warnings;
    if let Some(enabled) = request.pending_memory_reload {
        next_cfg.load_project_memory = enabled;
    }
    crate::prompt::refresh_context(&mut next_cfg);
    Ok((next_cfg, mode, baseline_thinking, trust_changed))
}

fn apply_guardrails_and_preferences(
    next_cfg: &mut ResolvedConfig,
    current: &ResolvedConfig,
    p: &FileConfig,
    g: &FileConfig,
) {
    next_cfg.sandbox_enabled = if next_cfg.policy_mode == PolicyMode::Yolo && !current.read_only {
        false
    } else {
        current.security.sandbox_enabled(p, g)
    };
    if let Some(ttl) = p.cache_ttl.or(g.cache_ttl) {
        next_cfg.cache_ttl = ttl;
    }
    next_cfg.max_turn_steps = current.security.max_turn_steps(p, g);
    next_cfg.max_subagent_steps = p
        .max_subagent_steps
        .or(g.max_subagent_steps)
        .filter(|&n| n > 0);
    next_cfg.max_turn_duration_secs = p
        .max_turn_duration_secs
        .or(g.max_turn_duration_secs)
        .filter(|&n| n > 0);
    next_cfg.subagent_timeout_secs = match p.subagent_timeout_secs.or(g.subagent_timeout_secs) {
        Some(0) => None,
        Some(secs) => Some(secs),
        None => Some(600),
    };
    next_cfg.max_provider_retries = p
        .max_provider_retries
        .or(g.max_provider_retries)
        .unwrap_or(5);
    next_cfg.max_token_continuations = p
        .max_token_continuations
        .or(g.max_token_continuations)
        .unwrap_or(3);
    next_cfg.max_todo_closure_nudges = p
        .max_todo_closure_nudges
        .or(g.max_todo_closure_nudges)
        .unwrap_or(2);
    next_cfg.doom_loop_warn_threshold = p
        .doom_loop_warn_threshold
        .or(g.doom_loop_warn_threshold)
        .unwrap_or(3);
    next_cfg.doom_loop_break_threshold = p
        .doom_loop_break_threshold
        .or(g.doom_loop_break_threshold)
        .unwrap_or(5);
    next_cfg.max_consecutive_error_steps = p
        .max_consecutive_error_steps
        .or(g.max_consecutive_error_steps)
        .unwrap_or(8);
    next_cfg.synthesize_on_max_steps = p
        .synthesize_on_max_steps
        .or(g.synthesize_on_max_steps)
        .unwrap_or(true);
    next_cfg.strict_read_before_edit = p
        .strict_read_before_edit
        .or(g.strict_read_before_edit)
        .unwrap_or(true);
    next_cfg.load_skills =
        !current.security.no_skills && p.load_skills.or(g.load_skills).unwrap_or(true);
    next_cfg.resume = ResumeConfig::merge(p.resume.as_ref(), g.resume.as_ref());
    next_cfg.sandbox_prefs = SandboxPreferences::merge(
        current.read_only,
        p.sandbox_policy.as_ref(),
        g.sandbox_policy.as_ref(),
    );
    next_cfg.tui =
        TuiPreferences::merge(current.security.fullscreen, p.tui.as_ref(), g.tui.as_ref());
    next_cfg.tui_theme = next_cfg.tui.theme.clone();
    next_cfg.tui_expand = next_cfg.tui.expand.clone();
    next_cfg.show_live_thinking = next_cfg.tui.show_live_thinking;
}

fn resolve_baseline_thinking(
    current: &ResolvedConfig,
    next_cfg: &ResolvedConfig,
    current_baseline: &ThinkingConfig,
    p: &FileConfig,
    g: &FileConfig,
) -> Result<ThinkingConfig, CliError> {
    if current.explicit_cli_effort {
        Ok(current_baseline.clone())
    } else if let Some(raw) = p.effort.as_deref().or(g.effort.as_deref()) {
        Ok(parse_thinking_spec(raw)?)
    } else if !next_cfg.catalog_entry.capabilities.supports_thinking {
        Ok(ThinkingConfig::disabled())
    } else {
        let default_effort = if next_cfg.catalog_entry.model_id == "claude-opus-5-6" {
            ReasoningEffort::High
        } else {
            ReasoningEffort::Medium
        };
        Ok(ThinkingConfig::adaptive(default_effort))
    }
}

fn resolve_reloaded_approval(
    current_cfg: &ResolvedConfig,
    next_cfg: &mut ResolvedConfig,
    p: &FileConfig,
    g: &FileConfig,
    has_glob_err: bool,
    warnings: &mut Vec<String>,
) -> Result<(), CliError> {
    if current_cfg.explicit_config_path.is_none() && has_glob_err {
        next_cfg.approval = current_cfg.approval.clone();
        warnings.push(
            "kept active approval configuration because global config.toml could not be parsed"
                .to_owned(),
        );
        return Ok(());
    }
    let trusted_for_approval = if current_cfg.explicit_config_path.is_some() {
        p
    } else {
        g
    };
    let mut next_approval = trusted_for_approval.approval.clone().unwrap_or_default();
    if let Some(ref cli_approver) = current_cfg.explicit_cli_approver {
        next_approval.provider.clone_from(cli_approver);
    }
    let (provider, warning) = resolve_reloaded_approver(
        &current_cfg.approval.provider,
        &next_approval.provider,
        next_cfg.sandbox_enabled,
        next_cfg.policy_mode,
    )?;
    if let Some(warn) = warning {
        warnings.push(warn);
    }
    next_approval.provider = provider;
    next_cfg.approval = next_approval;
    Ok(())
}

const fn select_provider_update(policy: ReloadProviderPolicy) -> ProviderUpdate {
    match policy {
        ReloadProviderPolicy::AllowPlaceholder => ProviderUpdate::AllowPlaceholder,
        ReloadProviderPolicy::RequireConfigured => ProviderUpdate::RequireConfigured,
        ReloadProviderPolicy::KeepInjected => ProviderUpdate::Keep,
    }
}

fn persist_project_trust(cfg: &ResolvedConfig, trust_write: &PendingTrustWrite) {
    if cfg.ephemeral || !cfg.medal_home.is_absolute() {
        return;
    }
    let store_path = default_trusted_projects_path(&cfg.medal_home);
    match trust_write {
        PendingTrustWrite::None => {}
        PendingTrustWrite::Record(raw_bytes) => {
            if let Err(err) =
                record_project_config_trust_at(&store_path, &cfg.workspace_root, raw_bytes)
            {
                tracing::warn!(%err, path = %store_path.display(), "failed to persist project config trust");
            }
        }
        PendingTrustWrite::Revoke => {
            if let Err(err) = revoke_project_config_trust_at(&store_path, &cfg.workspace_root) {
                tracing::warn!(%err, path = %store_path.display(), "failed to revoke project config trust");
            }
        }
    }
}

#[cfg(test)]
mod perf_bench {
    use std::fmt::Write as _;
    use std::hint::black_box;
    use std::time::Instant;

    use tempfile::tempdir;

    use super::*;
    use crate::LaunchOptions;
    use crate::config::resolve_config;

    fn synthetic_models_dev_json(providers: usize, models_per_provider: usize) -> String {
        let mut json = String::from("{");
        for p in 0..providers {
            if p > 0 {
                json.push(',');
            }
            let _ = write!(
                json,
                "\"provider_{p:02}\":{{\"api\":\"https://api.p{p}.example.invalid/v1\",\"npm\":\"@ai-sdk/openai-compatible\",\"env\":[\"P{p}_API_KEY\"],\"models\":{{"
            );
            for m in 0..models_per_provider {
                if m > 0 {
                    json.push(',');
                }
                let _ = write!(
                    json,
                    "\"model-{p:02}-{m:03}\":{{\"name\":\"Provider {p} Model {m} Benchmark Entry\",\"reasoning\":true,\"tool_call\":true,\"temperature\":true,\"cost\":{{\"input\":2.5,\"output\":10.0}},\"limit\":{{\"context\":256000,\"output\":16384}}}}"
                );
            }
            json.push_str("}}");
        }
        json.push('}');
        json
    }

    #[test]
    #[ignore = "micro-benchmark for perf comparison"]
    fn bench_reload_catalog_validation_and_load() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("models.dev.json");
        let payload = synthetic_models_dev_json(25, 100); // 2,500 models
        std::fs::write(&cache_path, &payload).unwrap();

        let cli = LaunchOptions::new(dir.path().to_path_buf());
        let mut cfg =
            resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None).unwrap();
        cfg.cache_path = cache_path;
        cfg.medal_home = dir.path().to_path_buf();

        let global_cfg_path = dir.path().join("config.toml");
        let auth_path = dir.path().join("auth.json");
        let thinking = ThinkingConfig::disabled();
        let req = ReloadRequest {
            global_config_path: &global_cfg_path,
            auth_path: &auth_path,
            trust_project: None,
            live_policy_mode: PolicyMode::Standard,
            live_thinking: &thinking,
            yolo_confirmed: false,
            baseline_thinking: &thinking,
            pending_memory_reload: None,
            provider_policy: ReloadProviderPolicy::AllowPlaceholder,
        };

        // Warm once to simulate post-startup reload
        let _ = crate::catalog_cache::load_catalog_with_diagnostic(&cfg.cache_path);

        let mut samples = Vec::with_capacity(11);
        for _ in 0..11 {
            let start = Instant::now();
            let disk = load_disk_inputs(black_box(&cfg), &req).unwrap();
            let catalog = default_reload_catalog(black_box(&cfg));
            samples.push(start.elapsed().as_nanos());
            black_box((disk.issues.len(), catalog.len()));
        }
        samples.sort_unstable();
        println!(
            "BENCH reload_catalog_2500models_bytes={} p50_ns={}",
            payload.len(),
            samples[samples.len() / 2]
        );
    }
}
