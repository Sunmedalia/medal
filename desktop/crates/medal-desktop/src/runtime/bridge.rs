//! Background Tokio `SessionBridge` actor bridging [`medal_bootstrap::client::Client`] and GPUI.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ignore::WalkBuilder;
use medal_app::auth::{
    AuthStore, StoredCredential, env_var_for_provider, load_auth_store_lenient,
    normalize_provider_id, provider_endpoint_matches_official, validate_http_url,
};
use medal_app::credentials::summarize_model_auth_status;
use medal_app::prompt::collect_workspace_environment;
use medal_app::settings::parse_thinking_spec;
use medal_app::workspace::{Report as WorkspaceChangesReport, Status as WorkspaceChangeStatus};
use medal_bootstrap::LaunchOptions;
use medal_bootstrap::attachments::{
    MAX_IMAGE_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime, expand_at_mentions,
    extract_pdf_summary,
};
use medal_bootstrap::auth::default_auth_path;
use medal_bootstrap::catalog_cache::{
    default_catalog_cache_path, default_medal_home, fetch_and_cache_catalog,
    load_catalog_with_diagnostic,
};
use medal_bootstrap::client::{Client, Launch, NativeHost};
use medal_bootstrap::config::{
    ResolvedConfig, cli_base_url_applies_to_provider, credential_target,
    default_global_config_path, load_project_config_with_trust, load_toml_file_lenient,
    resolve_api_key_with_source, resolve_config_with_auth, resolve_live_target,
};
use medal_bootstrap::error::CliError;
use medal_bootstrap::reviewer::{dry_run_saved_verbose, dry_run_test_cli_verbose};
use medal_bootstrap::wiring::SessionWiringOptions;
use medal_core::{CoreError, ModelProvider, StoreError};
use medal_protocol::{
    AgentEvent, ContentBlock, ReasoningEffort, SessionId, ThinkingConfig, ThinkingMode, ToolCallId,
    TurnId, WireProtocol,
};
use medal_provider::gateway::discover_gateway_model;
use medal_provider::{
    CatalogModelEntry, DEFAULT_GEMINI_BASE_URL, DEFAULT_OLLAMA_BASE_URL, ModelCatalog,
    probe_provider_connection,
};
use medal_tools::multimodal::{MAX_IPYNB_BYTES, parse_ipynb_notebook};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::runtime::TokioRuntime;
use crate::runtime::git_ops::{self, GhPrCache};
use crate::runtime::protocol::{
    ApproverTestTarget, AttachmentDraft, BgJobView, BridgeEvent, CatalogModelChoice, ChangeRowView,
    ChangesSummaryView, ClipboardImageData, ConfigSnapshot, DefaultSettingsPatch,
    MemoryFileSummary, ProviderAuthSummary, ReviewScope, RuntimePrefsView, SkillSummary,
    ToolCallDeltaChunk, ToolProgressChunk, UiCommand,
};
use crate::runtime::session_store::format_session_busy_message;

/// Interval used to coalesce consecutive streaming text, thinking, tool-arg, and progress deltas (~60fps).
pub const STREAM_COALESCE_INTERVAL: Duration = Duration::from_millis(16);

const COMMAND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const INTERNAL_TASK_CHANNEL_CAPACITY: usize = 64;
const MAX_STREAM_BATCH_BYTES: usize = 64 * 1024;
const MAX_COALESCED_PROGRESS_LINES: usize = 20;
const MAX_COALESCED_PROGRESS_LINE_BYTES: usize = 512;
const MAX_ATTACHED_TEXT_FILE_BYTES: usize = 64 * 1024;
const MAX_ATTACHED_TOTAL_TEXT_BYTES: usize = 256 * 1024;
const MAX_ATTACHED_DIR_ENTRIES: usize = 200;
const MAX_ATTACHED_MEDIA_BYTES: usize = 16 * 1024 * 1024;

/// Lightweight shutdown tracker that does not retain the [`BridgeEvent`] channel receiver.
///
/// Storing this handle while a session bridge winds down ensures `event_tx` never blocks on a
/// full bounded buffer with zero readers.
#[derive(Debug, Clone)]
pub struct BridgeShutdownHandle {
    shutdown_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
}

impl BridgeShutdownHandle {
    /// Return `true` once the background bridge actor has released its session lock and exited.
    pub fn is_closed(&self) -> bool {
        *self.closed_rx.borrow()
    }

    /// Re-signal non-blocking shutdown.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Wait until the background bridge actor finishes shutting down.
    pub async fn shutdown_and_wait(&self) {
        let _ = self.shutdown_tx.send(true);
        let mut rx = self.closed_rx.clone();
        let _ = rx.wait_for(|&closed| closed).await;
    }
}

struct ClosedGuard(watch::Sender<bool>);
impl Drop for ClosedGuard {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// Handle owned by GPUI views to drive a background [`Client`] session actor.
///
/// Commands are dispatched over a bounded Tokio `mpsc` channel, while events arrive over an
/// `async_channel::Receiver` that GPUI's foreground async executor can `.await` directly.
#[derive(Debug, Clone)]
pub struct SessionBridgeHandle {
    cmd_tx: mpsc::Sender<UiCommand>,
    event_rx: async_channel::Receiver<BridgeEvent>,
    shutdown_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
}

impl SessionBridgeHandle {
    /// Enqueue a [`UiCommand`] without blocking the GPUI main thread.
    pub fn try_send(&self, cmd: UiCommand) -> Result<(), mpsc::error::TrySendError<UiCommand>> {
        self.cmd_tx.try_send(cmd)
    }

    /// Asynchronously send a [`UiCommand`] to the background bridge actor.
    pub async fn send(&self, cmd: UiCommand) -> Result<(), mpsc::error::SendError<UiCommand>> {
        self.cmd_tx.send(cmd).await
    }

    /// Borrow the event receiver for GPUI or async consumers.
    pub const fn events(&self) -> &async_channel::Receiver<BridgeEvent> {
        &self.event_rx
    }

    /// Clone the multi-consumer event receiver.
    pub fn clone_events(&self) -> async_channel::Receiver<BridgeEvent> {
        self.event_rx.clone()
    }

    /// Borrow the underlying command sender.
    pub const fn cmd_tx(&self) -> &mpsc::Sender<UiCommand> {
        &self.cmd_tx
    }

    /// Return `true` when the background bridge actor has terminated.
    pub fn is_closed(&self) -> bool {
        *self.closed_rx.borrow() || self.cmd_tx.is_closed()
    }

    /// Best-effort non-blocking shutdown request (succeeds even when `cmd_tx` is full).
    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.cmd_tx.try_send(UiCommand::Shutdown);
    }

    /// Request graceful shutdown, immediately drop `event_rx` so the actor cannot stall on a
    /// full event channel, and return a lightweight [`BridgeShutdownHandle`] for quit awaiting.
    pub fn into_shutdown_handle(self) -> BridgeShutdownHandle {
        self.request_shutdown();
        BridgeShutdownHandle {
            shutdown_tx: self.shutdown_tx,
            closed_rx: self.closed_rx,
        }
    }

    /// Request graceful shutdown and wait until the bridge actor exits and releases its lock.
    ///
    /// Concurrently drains any buffered `event_rx` items so a full event channel can never
    /// deadlock actor teardown while `&self` keeps `event_rx` open.
    pub async fn shutdown_and_wait(&self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.cmd_tx.try_send(UiCommand::Shutdown);
        let mut rx = self.closed_rx.clone();
        loop {
            if *rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                res = rx.changed() => {
                    if res.is_err() || *rx.borrow() {
                        break;
                    }
                }
                ev = self.event_rx.recv() => {
                    if ev.is_err() {
                        let _ = rx.wait_for(|&closed| closed).await;
                        break;
                    }
                }
            }
        }
    }
}

/// Build a production desktop [`Launch`] loading `~/.medal/config.toml`, trusted `.medal.toml`,
/// `~/.medal/auth.json`, and the local `models.dev` catalog cache.
///
/// Always sets `allow_unconfigured = true` and `interactive = true` so cold starts without API
/// keys succeed and prompt onboarding inside the desktop UI.
pub fn build_desktop_launch(
    workspace_root: &Path,
    trust_project_config: bool,
) -> Result<(Launch, Vec<String>), CliError> {
    let mut warnings = Vec::new();
    let medal_home = default_medal_home();
    let global_config_path = default_global_config_path();
    let auth_path = default_auth_path(&medal_home);
    let cache_path = default_catalog_cache_path();

    let (global_cfg, glob_err) = if global_config_path.is_absolute() {
        load_toml_file_lenient(&global_config_path)
    } else {
        (None, None)
    };
    if let Some(err) = glob_err {
        warnings.push(err);
    }

    let (project_cfg, project_trusted) = match load_project_config_with_trust(
        workspace_root,
        &medal_home,
        trust_project_config,
        trust_project_config,
    ) {
        Ok(loaded) => loaded,
        Err(err) => {
            warnings.push(err.to_string());
            (None, false)
        }
    };

    let (auth_store, auth_err) = load_auth_store_lenient(&auth_path);
    if let Some(err) = auth_err {
        warnings.push(err);
    }

    let (catalog, catalog_err) = if cache_path.is_absolute() {
        load_catalog_with_diagnostic(&cache_path)
    } else {
        (ModelCatalog::builtin(), None)
    };
    if let Some(err) = catalog_err {
        warnings.push(format!("models.dev cache fallback: {err}"));
    }

    let mut cli = LaunchOptions::new(workspace_root);
    cli.trust_project_config = project_trusted;

    let mut resolved = resolve_config_with_auth(
        &cli,
        global_cfg.clone(),
        project_cfg.clone(),
        &catalog,
        false,
        &auth_store,
        |key| std::env::var(key).ok(),
    )?;
    resolved.explicit_cli_trust_project_config = trust_project_config;
    for warn in &resolved.config_warnings {
        if !warnings.contains(warn) {
            warnings.push(warn.clone());
        }
    }

    let mut launch = Launch::new(resolved);
    launch.allow_unconfigured = true;
    launch.options = SessionWiringOptions {
        interactive: true,
        auto_title: true,
        catalog: Some(catalog),
        auth_store: Some(auth_store),
        global_cfg,
        project_cfg,
    };
    Ok((launch, warnings))
}

/// Probe custom gateway `/models` metadata on desktop startup when the resolved active model uses
/// a non-Anthropic custom `base_url` and is absent from the local catalog.
///
/// Mirrors CLI startup (`medal-cli/src/startup.rs`) and live model switching
/// (`medal-bootstrap/src/client.rs::resolve_model`) so gateway models start with their advertised
/// `context_window`, `max_output_tokens`, and pricing immediately on project open.
async fn hydrate_desktop_gateway_model(
    launch: &mut Launch,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    hydrate_desktop_gateway_model_with(launch, shutdown_rx, |entry, api_key| async move {
        discover_gateway_model(&entry, api_key.as_deref()).await
    })
    .await;
}

async fn hydrate_desktop_gateway_model_with<F, Fut>(
    launch: &mut Launch,
    shutdown_rx: &mut watch::Receiver<bool>,
    discover: F,
) where
    F: FnOnce(CatalogModelEntry, Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Option<CatalogModelEntry>, medal_core::ProviderError>>,
{
    let should_discover = launch.config.base_url.is_some()
        && launch.config.catalog_entry.protocol != WireProtocol::AnthropicMessages
        && launch.options.catalog.as_ref().is_none_or(|catalog| {
            catalog
                .lookup(
                    Some(&launch.config.catalog_entry.provider_id),
                    &launch.config.catalog_entry.model_id,
                )
                .is_none()
        });
    if !should_discover {
        return;
    }

    let probe_entry = launch.config.catalog_entry.clone();
    let api_key = launch.config.api_key.clone();
    let discover_fut = discover(probe_entry.clone(), api_key);
    tokio::pin!(discover_fut);

    let discovered = loop {
        tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
            result = &mut discover_fut => {
                match result {
                    Ok(Some(found)) => break found,
                    Ok(None) => {
                        tracing::debug!(
                            provider = %probe_entry.provider_id,
                            model = %probe_entry.model_id,
                            "gateway did not list startup model; using resolved defaults"
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::debug!(
                            provider = %probe_entry.provider_id,
                            model = %probe_entry.model_id,
                            error = %err,
                            "gateway startup model discovery unavailable; using resolved defaults"
                        );
                        return;
                    }
                }
            }
        }
    };

    let catalog = launch
        .options
        .catalog
        .get_or_insert_with(ModelCatalog::builtin);
    catalog.insert(discovered);

    let fallback_auth = AuthStore::default();
    let auth = launch.options.auth_store.as_ref().unwrap_or(&fallback_auth);
    let prev_thinking = launch.config.thinking.clone();
    let provider_id = launch.config.catalog_entry.provider_id.clone();
    let model_id = launch.config.model_id.clone();

    if let Ok(mut refreshed) = resolve_live_target(
        &launch.config,
        launch.options.global_cfg.as_ref(),
        launch.options.project_cfg.as_ref(),
        catalog,
        Some(&provider_id),
        &model_id,
        prev_thinking.effort,
        auth,
        |key| std::env::var(key).ok(),
    ) {
        if matches!(prev_thinking.mode, ThinkingMode::Disabled)
            || (refreshed.catalog_entry.capabilities.supports_thinking
                && matches!(prev_thinking.mode, ThinkingMode::Budget { .. }))
        {
            refreshed.thinking = prev_thinking;
        }
        catalog.insert(refreshed.catalog_entry.clone());
        launch.config = refreshed;
    }
}

/// Spawn a production background session bridge actor for `workspace_root` on `rt`.
///
/// Disk configuration loading and [`Client`] startup execute entirely on the Tokio runtime so
/// calling this from the GPUI main thread never blocks frame rendering.
pub fn spawn_session_bridge(
    rt: &TokioRuntime,
    workspace_root: PathBuf,
    resume: Option<SessionId>,
) -> SessionBridgeHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let (event_tx, event_rx) = async_channel::bounded(EVENT_CHANNEL_CAPACITY);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (closed_tx, closed_rx) = watch::channel(false);

    drop(rt.spawn(async move {
        let _closed_guard = ClosedGuard(closed_tx);
        if *shutdown_rx.borrow() {
            let _ = event_tx.try_send(BridgeEvent::BridgeClosed);
            return;
        }
        let ws_for_load = workspace_root.clone();
        let loaded = tokio::task::spawn_blocking(move || build_desktop_launch(&ws_for_load, false))
            .await
            .map_err(|err| CliError::Config(format!("launch preparation task failed: {err}")))
            .and_then(|res| res);

        if *shutdown_rx.borrow() {
            let _ = event_tx.try_send(BridgeEvent::BridgeClosed);
            return;
        }

        match loaded {
            Ok((mut launch, startup_warnings)) => {
                hydrate_desktop_gateway_model(&mut launch, &mut shutdown_rx).await;
                if *shutdown_rx.borrow() {
                    let _ = event_tx.try_send(BridgeEvent::BridgeClosed);
                    return;
                }
                let strategy = LaunchStrategy::DesktopDisk { workspace_root };
                Box::pin(run_bridge_actor(
                    launch,
                    resume,
                    startup_warnings,
                    strategy,
                    cmd_rx,
                    shutdown_rx,
                    event_tx,
                ))
                .await;
            }
            Err(err) => {
                let _ = event_tx.try_send(BridgeEvent::Notice {
                    text: format!("Failed to load Medal configuration: {err}"),
                    is_error: true,
                });
                let _ = event_tx.try_send(BridgeEvent::BridgeClosed);
            }
        }
    }));

    SessionBridgeHandle {
        cmd_tx,
        event_rx,
        shutdown_tx,
        closed_rx,
    }
}

/// Spawn a background session bridge actor with an explicit [`Launch`] bundle.
///
/// Primarily intended for deterministic offline integration tests injecting a mock
/// [`ModelProvider`] and temporary workspace/session directories.
pub fn spawn_session_bridge_with_launch(
    rt: &TokioRuntime,
    launch: Launch,
    resume: Option<SessionId>,
) -> SessionBridgeHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let (event_tx, event_rx) = async_channel::bounded(EVENT_CHANNEL_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (closed_tx, closed_rx) = watch::channel(false);

    let strategy = LaunchStrategy::Custom {
        template_config: Box::new(launch.config.clone()),
        template_options: Box::new(launch.options.clone()),
        provider: launch.provider.clone(),
        allow_unconfigured: launch.allow_unconfigured,
    };

    drop(rt.spawn(async move {
        let _closed_guard = ClosedGuard(closed_tx);
        Box::pin(run_bridge_actor(
            launch,
            resume,
            Vec::new(),
            strategy,
            cmd_rx,
            shutdown_rx,
            event_tx,
        ))
        .await;
    }));

    SessionBridgeHandle {
        cmd_tx,
        event_rx,
        shutdown_tx,
        closed_rx,
    }
}

/// Collect live model picker candidates with auth readiness & badges from a running [`NativeHost`].
pub fn collect_catalog_models(host: &NativeHost) -> Vec<CatalogModelChoice> {
    let fallback_catalog = ModelCatalog::builtin();
    let fallback_auth = AuthStore::default();
    let catalog = host.catalog().unwrap_or(&fallback_catalog);
    let auth_store = host.auth_store().unwrap_or(&fallback_auth);
    collect_catalog_models_with_env(host.config(), catalog, auth_store, &|key| {
        std::env::var(key).ok()
    })
}

/// Pure testable helper computing [`CatalogModelChoice`] entries with an injected env lookup.
pub fn collect_catalog_models_with_env(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Vec<CatalogModelChoice> {
    let mut entries: BTreeMap<(String, String), CatalogModelEntry> = BTreeMap::new();
    for entry in catalog.list_entries(None) {
        entries.insert(
            (entry.provider_id.clone(), entry.model_id.clone()),
            entry.clone(),
        );
    }
    entries.insert(
        (
            cfg.catalog_entry.provider_id.clone(),
            cfg.catalog_entry.model_id.clone(),
        ),
        cfg.catalog_entry.clone(),
    );

    let mut choices: Vec<CatalogModelChoice> = entries
        .values()
        .map(|entry| catalog_choice_from_entry(entry, cfg, auth_store, env_lookup))
        .collect();

    choices.sort_by(|a, b| {
        b.auth_ready
            .cmp(&a.auth_ready)
            .then_with(|| {
                provider_sort_rank(&a.provider_id).cmp(&provider_sort_rank(&b.provider_id))
            })
            .then_with(|| a.provider_id.cmp(&b.provider_id))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
    choices
}

fn catalog_choice_from_entry(
    entry: &CatalogModelEntry,
    cfg: &ResolvedConfig,
    auth_store: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> CatalogModelChoice {
    let active_pid = cfg.catalog_entry.provider_id.as_str();
    let saved_cred = auth_store.get(&entry.provider_id);
    let mut effective = entry.clone();

    let source = if entry.model_id == cfg.catalog_entry.model_id
        && entry.provider_id == cfg.catalog_entry.provider_id
    {
        cfg.api_key_source.clone()
    } else {
        let catalog_default_base = entry.base_url.clone();
        let saved_base = saved_cred.and_then(|c| c.base_url().map(str::to_owned));
        let scoped_cli_base = cfg
            .cli_base_url
            .as_ref()
            .filter(|_| {
                cli_base_url_applies_to_provider(
                    cfg.cli_base_url.as_deref(),
                    cfg.cli_provider.as_deref(),
                    active_pid,
                    &entry.provider_id,
                    saved_cred.is_some(),
                )
            })
            .cloned();
        effective.base_url = scoped_cli_base
            .or_else(|| saved_base.clone())
            .or_else(|| catalog_default_base.clone());

        let endpoint_matches_saved = saved_cred.is_some_and(|cred| {
            cred.base_url().map_or_else(
                || {
                    effective
                        .base_url
                        .as_deref()
                        .map(|u| u.trim_end_matches('/'))
                        == catalog_default_base
                            .as_deref()
                            .map(|u| u.trim_end_matches('/'))
                },
                |url| {
                    effective
                        .base_url
                        .as_deref()
                        .map(|u| u.trim_end_matches('/'))
                        == Some(url.trim_end_matches('/'))
                },
            )
        });
        if endpoint_matches_saved
            && let Some(saved_proto) = saved_cred.and_then(StoredCredential::protocol)
            && (saved_base.is_some()
                || !matches!(
                    effective.provider_id.as_str(),
                    "anthropic" | "openai" | "deepseek"
                ))
        {
            effective.protocol = saved_proto;
        }

        let (_, src) = resolve_api_key_with_source(
            None,
            &effective,
            catalog_default_base.as_deref(),
            auth_store,
            env_lookup,
        );
        src
    };

    let (auth_ready, auth_tag) = summarize_model_auth_status(
        credential_target(&effective),
        source,
        saved_cred,
        active_pid,
        false,
        None,
    );

    CatalogModelChoice {
        provider_id: entry.provider_id.clone(),
        model_id: entry.model_id.clone(),
        display_name: entry.display_name.clone(),
        protocol: effective.protocol,
        context_window: entry.capabilities.context_window,
        max_output_tokens: entry.capabilities.max_output_tokens,
        supports_thinking: entry.capabilities.supports_thinking,
        pricing: entry.pricing,
        auth_ready,
        auth_tag,
    }
}

/// Collect redacted provider credential summaries from a running [`NativeHost`].
pub fn collect_auth_summaries(host: &NativeHost) -> Vec<ProviderAuthSummary> {
    host.auth_store()
        .map_or_else(Vec::new, collect_auth_summaries_from_store)
}

/// Collect redacted [`ProviderAuthSummary`] entries from an [`AuthStore`].
pub fn collect_auth_summaries_from_store(auth: &AuthStore) -> Vec<ProviderAuthSummary> {
    auth.providers
        .iter()
        .map(|(provider_id, cred)| ProviderAuthSummary {
            provider_id: provider_id.clone(),
            masked_secret: cred.display_mask(),
            base_url: cred.base_url().map(str::to_owned),
            protocol: cred.protocol(),
            is_keychain: matches!(cred, StoredCredential::Keychain { .. }),
        })
        .collect()
}

/// Collect a complete live [`ConfigSnapshot`] from a running [`NativeHost`].
pub fn collect_config_snapshot(host: &NativeHost) -> ConfigSnapshot {
    let cfg = host.config();
    let global = host.global_config();
    let custom_models = global.map_or_else(BTreeMap::new, |g| g.models.clone());
    let runtime = RuntimePrefsView {
        default_provider: global.and_then(|g| g.provider.clone()),
        default_model: global.and_then(|g| g.model.clone()),
        default_effort: global.and_then(|g| g.effort.clone()),
        default_policy_mode: global.and_then(|g| g.policy_mode.clone()),
        cache_ttl: cfg.cache_ttl,
        load_skills: cfg.load_skills,
        load_project_memory: cfg.load_project_memory,
        strict_read_before_edit: cfg.strict_read_before_edit,
        synthesize_on_max_steps: cfg.synthesize_on_max_steps,
        max_tokens: cfg.max_tokens,
        saved_max_tokens: global.and_then(|g| g.max_tokens),
        max_turn_steps: cfg.max_turn_steps,
        max_subagent_steps: cfg.max_subagent_steps,
        max_turn_duration_secs: cfg.max_turn_duration_secs,
        subagent_timeout_secs: cfg.subagent_timeout_secs,
        saved_subagent_timeout_secs: global.and_then(|g| g.subagent_timeout_secs),
        max_provider_retries: cfg.max_provider_retries,
        resume: cfg.resume,
    };
    let skills = cfg
        .skills
        .iter()
        .map(|s| SkillSummary {
            name: s.name.clone(),
            scope: s.scope.label().to_owned(),
            description: s.description.clone(),
            path: (!s.path.as_os_str().is_empty()).then(|| s.path.clone()),
            estimated_tokens: s.estimated_tokens,
            user_invocable: s.user_invocable,
            disable_model_invocation: s.disable_model_invocation,
            truncated: s.truncated,
        })
        .collect();
    let memory_files = cfg
        .memory_files
        .iter()
        .map(|m| MemoryFileSummary {
            path: m.path.clone(),
            scope: m.scope.label().to_owned(),
            bytes: m.bytes,
            estimated_tokens: m.estimated_tokens,
            truncated: m.truncated,
        })
        .collect();
    let has_project_config = cfg.workspace_root.join(".medal.toml").is_file();
    let catalog_model_count = host
        .catalog()
        .map_or_else(|| ModelCatalog::builtin().len(), ModelCatalog::len);

    ConfigSnapshot {
        approval: cfg.approval.clone(),
        sandbox_prefs: cfg.sandbox_prefs.clone(),
        sandbox_enabled: cfg.sandbox_enabled,
        read_only: cfg.read_only,
        custom_models,
        runtime,
        skills,
        memory_files,
        trust_project_config: cfg.trust_project_config,
        has_project_config,
        catalog_model_count,
    }
}

const fn provider_sort_rank(provider_id: &str) -> u8 {
    match provider_id.as_bytes() {
        b"anthropic" => 0,
        b"openai" => 1,
        b"deepseek" => 2,
        b"google" | b"gemini" => 3,
        b"ollama" => 4,
        _ => 5,
    }
}

enum LaunchStrategy {
    DesktopDisk {
        workspace_root: PathBuf,
    },
    Custom {
        template_config: Box<ResolvedConfig>,
        template_options: Box<SessionWiringOptions>,
        provider: Option<Arc<dyn ModelProvider>>,
        allow_unconfigured: bool,
    },
}

impl LaunchStrategy {
    fn remember_active_model(&mut self, cfg: &ResolvedConfig) {
        if let Self::Custom {
            template_config, ..
        } = self
        {
            template_config.model_id.clone_from(&cfg.model_id);
            template_config.catalog_entry = cfg.catalog_entry.clone();
            template_config.base_url.clone_from(&cfg.base_url);
            template_config.api_key.clone_from(&cfg.api_key);
            template_config.api_key_source = cfg.api_key_source.clone();
            template_config.extra_headers = cfg.extra_headers.clone();
            template_config.api_version.clone_from(&cfg.api_version);
            template_config.budget = cfg.budget;
            template_config.max_tokens = cfg.max_tokens;
            template_config.thinking = cfg.thinking.clone();
        }
    }

    fn remember_active_thinking(&mut self, thinking: &ThinkingConfig) {
        if let Self::Custom {
            template_config, ..
        } = self
        {
            template_config.thinking = thinking.clone();
        }
    }

    async fn build_switch_launch(
        &self,
        host: &NativeHost,
    ) -> Result<(Launch, Vec<String>), CliError> {
        match self {
            Self::DesktopDisk { workspace_root } => {
                let ws = workspace_root.clone();
                let trust = host.config().explicit_cli_trust_project_config;
                tokio::task::spawn_blocking(move || build_desktop_launch(&ws, trust))
                    .await
                    .map_err(|err| {
                        CliError::Config(format!("switch launch preparation task failed: {err}"))
                    })?
            }
            Self::Custom {
                template_config,
                template_options,
                provider,
                allow_unconfigured,
            } => {
                let mut config = (**template_config).clone();
                // Allow resumed sessions to restore their persisted settings instead of being
                // forced back to initial launch flags.
                config.explicit_cli_model = false;
                config.explicit_cli_provider = false;
                config.explicit_cli_effort = false;
                config.explicit_cli_mode = false;
                let mut options = (**template_options).clone();
                if let Some(catalog) = host.catalog() {
                    options.catalog = Some(catalog.clone());
                }
                if let Some(auth) = host.auth_store() {
                    options.auth_store = Some(auth.clone());
                }
                Ok((
                    Launch {
                        config,
                        options,
                        provider: provider.clone(),
                        allow_unconfigured: *allow_unconfigured,
                    },
                    Vec::new(),
                ))
            }
        }
    }
}

#[derive(Debug, Default)]
struct PendingStreamBatch {
    turn_id: Option<TurnId>,
    text_delta: String,
    thinking_delta: String,
    tool_delta_turn_id: Option<TurnId>,
    tool_deltas: Vec<ToolCallDeltaChunk>,
    tool_progress: Vec<(ToolCallId, VecDeque<String>)>,
    first_delta_at: Option<Instant>,
}

impl PendingStreamBatch {
    fn is_empty(&self) -> bool {
        self.text_delta.is_empty()
            && self.thinking_delta.is_empty()
            && self.tool_deltas.is_empty()
            && self.tool_progress.is_empty()
    }

    fn byte_len(&self) -> usize {
        let tool_delta_bytes: usize = self.tool_deltas.iter().map(|c| c.args_delta.len()).sum();
        let progress_bytes: usize = self
            .tool_progress
            .iter()
            .flat_map(|(_, lines)| lines.iter())
            .map(String::len)
            .sum();
        self.text_delta
            .len()
            .saturating_add(self.thinking_delta.len())
            .saturating_add(tool_delta_bytes)
            .saturating_add(progress_bytes)
    }

    fn clear(&mut self) {
        self.turn_id = None;
        self.text_delta.clear();
        self.thinking_delta.clear();
        self.tool_delta_turn_id = None;
        self.tool_deltas.clear();
        self.tool_progress.clear();
        self.first_delta_at = None;
    }

    fn push_tool_delta(
        &mut self,
        turn_id: TurnId,
        call_id: ToolCallId,
        name: Option<String>,
        args_delta: String,
    ) {
        self.tool_delta_turn_id = Some(turn_id);
        if let Some(existing) = self.tool_deltas.iter_mut().find(|c| c.call_id == call_id) {
            if existing.name.is_none() && name.is_some() {
                existing.name = name;
            }
            existing.args_delta.push_str(&args_delta);
        } else {
            self.tool_deltas.push(ToolCallDeltaChunk {
                call_id,
                name,
                args_delta,
            });
        }
    }

    fn push_tool_progress(&mut self, call_id: ToolCallId, message: &str) {
        let entry = if let Some((_, lines)) =
            self.tool_progress.iter_mut().find(|(id, _)| *id == call_id)
        {
            lines
        } else {
            self.tool_progress.push((call_id, VecDeque::new()));
            let idx = self.tool_progress.len() - 1;
            &mut self.tool_progress[idx].1
        };

        for raw_line in message.lines() {
            let trimmed = raw_line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            if entry.len() >= MAX_COALESCED_PROGRESS_LINES {
                let _ = entry.pop_front();
            }
            let (bounded, _) =
                medal_protocol::truncate_utf8_prefix(trimmed, MAX_COALESCED_PROGRESS_LINE_BYTES);
            entry.push_back(bounded.to_owned());
        }
    }

    fn take_events(&mut self) -> Vec<BridgeEvent> {
        if self.is_empty() {
            self.clear();
            return Vec::new();
        }
        let mut events = Vec::with_capacity(3);
        if (!self.text_delta.is_empty() || !self.thinking_delta.is_empty())
            && let Some(turn_id) = self.turn_id.take()
        {
            events.push(BridgeEvent::StreamBatch {
                turn_id,
                text_delta: std::mem::take(&mut self.text_delta),
                thinking_delta: std::mem::take(&mut self.thinking_delta),
            });
        } else {
            self.turn_id = None;
            self.text_delta.clear();
            self.thinking_delta.clear();
        }

        if !self.tool_deltas.is_empty()
            && let Some(turn_id) = self.tool_delta_turn_id.take()
        {
            events.push(BridgeEvent::ToolCallDeltaBatch {
                turn_id,
                deltas: std::mem::take(&mut self.tool_deltas),
            });
        } else {
            self.tool_delta_turn_id = None;
            self.tool_deltas.clear();
        }

        if !self.tool_progress.is_empty() {
            let updates: Vec<ToolProgressChunk> = std::mem::take(&mut self.tool_progress)
                .into_iter()
                .filter_map(|(call_id, lines)| {
                    if lines.is_empty() {
                        return None;
                    }
                    let total_len: usize = lines
                        .iter()
                        .map(String::len)
                        .sum::<usize>()
                        .saturating_add(lines.len().saturating_sub(1));
                    let mut message = String::with_capacity(total_len);
                    for (i, line) in lines.iter().enumerate() {
                        if i > 0 {
                            message.push('\n');
                        }
                        message.push_str(line);
                    }
                    Some(ToolProgressChunk { call_id, message })
                })
                .collect();
            if !updates.is_empty() {
                events.push(BridgeEvent::ToolProgressBatch { updates });
            }
        }

        self.first_delta_at = None;
        events
    }

    fn should_flush_now(&self) -> bool {
        self.byte_len() >= MAX_STREAM_BATCH_BYTES
            || self
                .first_delta_at
                .is_some_and(|started| started.elapsed() >= STREAM_COALESCE_INTERVAL)
    }
}

#[derive(Clone)]
struct BridgeEventTx {
    tx: async_channel::Sender<BridgeEvent>,
    shutdown_rx: watch::Receiver<bool>,
}

impl BridgeEventTx {
    fn new(tx: async_channel::Sender<BridgeEvent>, shutdown_rx: watch::Receiver<bool>) -> Self {
        Self { tx, shutdown_rx }
    }

    async fn send(&self, event: BridgeEvent) -> bool {
        if *self.shutdown_rx.borrow() {
            return false;
        }
        let mut shutdown = self.shutdown_rx.clone();
        let send_fut = self.tx.send(event);
        tokio::pin!(send_fut);
        loop {
            tokio::select! {
                biased;
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        return false;
                    }
                }
                res = &mut send_fut => return res.is_ok(),
            }
        }
    }

    fn try_send(&self, event: BridgeEvent) {
        let _ = self.tx.try_send(event);
    }
}

async fn flush_pending(pending: &mut PendingStreamBatch, event_tx: &BridgeEventTx) -> bool {
    for event in pending.take_events() {
        if !event_tx.send(event).await {
            return false;
        }
    }
    true
}

async fn send_event(event_tx: &BridgeEventTx, event: BridgeEvent) -> bool {
    event_tx.send(event).await
}

async fn emit_session_opened(
    client: &Client,
    extra_warnings: &[String],
    event_tx: &BridgeEventTx,
) -> bool {
    let entries = match client.active_branch().await {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(%err, "failed to load active branch entries on session open");
            Vec::new()
        }
    };
    let host = client.host();
    let cfg = host.config();
    let live = client.runtime_state();
    let workspace_root = host.workspace_root().to_path_buf();
    let sandbox_enabled = host.sandbox_enabled();

    let ws_for_git = workspace_root.clone();
    let git_branch = tokio::task::spawn_blocking(move || {
        collect_workspace_environment(&ws_for_git, sandbox_enabled, "sh").git_branch
    })
    .await
    .ok()
    .flatten();

    let mut warnings = Vec::new();
    for warn in extra_warnings.iter().chain(host.warnings.iter()) {
        if !warnings.contains(warn) {
            warnings.push(warn.clone());
        }
    }

    let opened = BridgeEvent::SessionOpened {
        session_id: client.handle().session_id(),
        workspace_root,
        git_branch,
        model_id: cfg.model_id.clone(),
        provider_id: cfg.catalog_entry.provider_id.clone(),
        policy_mode: live.policy_mode,
        thinking: live.thinking,
        sandbox_enabled,
        provider_ready: host.provider_ready(),
        entries,
        pricing: cfg.catalog_entry.pricing,
        warnings,
    };
    if !send_event(event_tx, opened).await {
        return false;
    }
    if !emit_catalog_updated(host, event_tx).await {
        return false;
    }
    emit_config_snapshot(host, event_tx).await
}

async fn emit_config_snapshot(host: &NativeHost, event_tx: &BridgeEventTx) -> bool {
    send_event(
        event_tx,
        BridgeEvent::ConfigSnapshot(Box::new(collect_config_snapshot(host))),
    )
    .await
}

async fn emit_catalog_updated(host: &NativeHost, event_tx: &BridgeEventTx) -> bool {
    send_event(
        event_tx,
        BridgeEvent::CatalogUpdated {
            models: collect_catalog_models(host),
            configured_providers: collect_auth_summaries(host),
            permission_rules: host.config().policy_rules.clone(),
        },
    )
    .await
}

async fn emit_notice(event_tx: &BridgeEventTx, text: impl Into<String>, is_error: bool) -> bool {
    send_event(
        event_tx,
        BridgeEvent::Notice {
            text: text.into(),
            is_error,
        },
    )
    .await
}

async fn emit_config_error(event_tx: &BridgeEventTx, text: impl Into<String>) -> bool {
    send_event(event_tx, BridgeEvent::ConfigError(text.into())).await
}

fn thinking_effort_config_value(thinking: &ThinkingConfig) -> String {
    match thinking.mode {
        ThinkingMode::Disabled => "off".to_owned(),
        ThinkingMode::Adaptive { .. } | ThinkingMode::Budget { .. } => thinking
            .effort
            .unwrap_or(ReasoningEffort::Medium)
            .as_str()
            .to_owned(),
    }
}

async fn persist_active_model_default(client: &mut Client, strategy: &mut LaunchStrategy) {
    let (ephemeral, has_explicit_path, provider_id, model_id, thinking) = {
        let cfg = client.host().config();
        strategy.remember_active_model(cfg);
        (
            cfg.ephemeral,
            cfg.explicit_config_path.is_some(),
            cfg.catalog_entry.provider_id.clone(),
            cfg.model_id.clone(),
            cfg.thinking.clone(),
        )
    };
    if matches!(strategy, LaunchStrategy::DesktopDisk { .. }) && !ephemeral && !has_explicit_path {
        let patch = DefaultSettingsPatch {
            provider: Some(provider_id),
            model: Some(model_id),
            effort: Some(thinking_effort_config_value(&thinking)),
            policy_mode: None,
            cache_ttl: None,
        };
        if let Err(err) = Box::pin(client.host_mut().save_default_settings(patch)).await {
            tracing::warn!(%err, "failed to persist selected default model");
        }
    }
}

async fn persist_active_thinking_default(client: &mut Client, strategy: &mut LaunchStrategy) {
    let (ephemeral, has_explicit_path, thinking) = {
        let cfg = client.host().config();
        strategy.remember_active_thinking(&cfg.thinking);
        (
            cfg.ephemeral,
            cfg.explicit_config_path.is_some(),
            cfg.thinking.clone(),
        )
    };
    if matches!(strategy, LaunchStrategy::DesktopDisk { .. }) && !ephemeral && !has_explicit_path {
        let patch = DefaultSettingsPatch {
            provider: None,
            model: None,
            effort: Some(thinking_effort_config_value(&thinking)),
            policy_mode: None,
            cache_ttl: None,
        };
        if let Err(err) = Box::pin(client.host_mut().save_default_settings(patch)).await {
            tracing::warn!(%err, "failed to persist selected default thinking effort");
        }
    }
}

#[derive(Default)]
struct BridgeTasks {
    git_refresh: Option<JoinHandle<()>>,
    git_diff: Option<JoinHandle<()>>,
    git_action: Option<JoinHandle<()>>,
    pr_create: Option<JoinHandle<()>>,
    code_review: Option<JoinHandle<()>>,
    changes_refresh: Option<JoinHandle<()>>,
    change_diff: Option<JoinHandle<()>>,
    change_restore: Option<JoinHandle<()>>,
    prompt_tasks: Vec<JoinHandle<()>>,
    model_switch: Option<JoinHandle<()>>,
    probe: Option<JoinHandle<()>>,
    approver_test: Option<JoinHandle<()>>,
    compact: Option<JoinHandle<()>>,
    models_sync: Option<JoinHandle<()>>,
    session_gen: u64,
    git_gen: u64,
    review_token: u64,
    compact_token: u64,
    models_token: u64,
}

impl BridgeTasks {
    fn replace(slot: &mut Option<JoinHandle<()>>, next: JoinHandle<()>) {
        if let Some(prev) = slot.replace(next) {
            prev.abort();
        }
    }

    fn push_prompt_task(&mut self, handle: JoinHandle<()>) {
        self.prompt_tasks.retain(|h| !h.is_finished());
        self.prompt_tasks.push(handle);
    }

    fn next_review_token(&mut self) -> u64 {
        self.review_token = self.review_token.wrapping_add(1);
        self.review_token
    }

    fn next_compact_token(&mut self) -> u64 {
        self.compact_token = self.compact_token.wrapping_add(1);
        self.compact_token
    }

    fn next_models_token(&mut self) -> u64 {
        self.models_token = self.models_token.wrapping_add(1);
        self.models_token
    }

    fn abort_git_dependent(&mut self) {
        self.git_gen = self.git_gen.wrapping_add(1);
        self.review_token = self.review_token.wrapping_add(1);
        for slot in [
            &mut self.git_refresh,
            &mut self.git_diff,
            &mut self.git_action,
            &mut self.pr_create,
            &mut self.code_review,
        ] {
            if let Some(task) = slot.take() {
                task.abort();
            }
        }
    }

    fn abort_all(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.compact_token = self.compact_token.wrapping_add(1);
        self.models_token = self.models_token.wrapping_add(1);
        self.abort_git_dependent();
        for handle in self.prompt_tasks.drain(..) {
            handle.abort();
        }
        for slot in [
            &mut self.changes_refresh,
            &mut self.change_diff,
            &mut self.change_restore,
            &mut self.model_switch,
            &mut self.probe,
            &mut self.approver_test,
            &mut self.compact,
            &mut self.models_sync,
        ] {
            if let Some(task) = slot.take() {
                task.abort();
            }
        }
    }
}

enum InternalTaskDone {
    ModelsDevFetched {
        token: u64,
        result: Result<ModelCatalog, String>,
    },
    CodeReviewPromptReady {
        epoch: u64,
        session_gen: u64,
        git_gen: u64,
        token: u64,
        request_seq: u64,
        label: String,
        result: Result<String, String>,
    },
    CompactFinished {
        epoch: u64,
        session_gen: u64,
        token: u64,
        result: Result<AgentEvent, String>,
    },
    PromptPrepared {
        epoch: u64,
        steer: bool,
        result: Result<(Vec<ContentBlock>, Vec<String>), String>,
    },
    ModelDiscoveryReady {
        epoch: u64,
        model: String,
        discovered: Option<CatalogModelEntry>,
    },
    ChangesRefreshed {
        epoch: u64,
        from_turn: usize,
        result: Result<ChangesSummaryView, String>,
    },
    ChangeDiffReady {
        epoch: u64,
        request_id: u64,
        path: String,
        result: Result<String, String>,
    },
    ChangeRestoreReady {
        epoch: u64,
        from_turn: usize,
        outcome: ChangeRestoreOutcome,
    },
}

enum ChangeRestoreOutcome {
    Restored {
        summary: ChangesSummaryView,
        restored: usize,
    },
    StalePath {
        summary: ChangesSummaryView,
        message: String,
    },
    Error(String),
}
#[allow(clippy::too_many_lines)]
async fn run_bridge_actor(
    launch: Launch,
    resume: Option<SessionId>,
    startup_warnings: Vec<String>,
    mut strategy: LaunchStrategy,
    mut cmd_rx: mpsc::Receiver<UiCommand>,
    mut shutdown_rx: watch::Receiver<bool>,
    raw_event_tx: async_channel::Sender<BridgeEvent>,
) {
    let event_tx = BridgeEventTx::new(raw_event_tx, shutdown_rx.clone());
    if *shutdown_rx.borrow() {
        event_tx.try_send(BridgeEvent::BridgeClosed);
        return;
    }

    let client_res = match resume {
        Some(session_id) => Box::pin(Client::resume(launch, session_id)).await,
        None => Box::pin(Client::new_session(launch)).await,
    };
    let mut client = match client_res {
        Ok(client) => client,
        Err(err) => {
            if let Some(session_id) = extract_session_busy(&err) {
                event_tx.try_send(BridgeEvent::SessionBusy {
                    session_id,
                    message: format_session_busy_message(session_id),
                });
            } else {
                event_tx.try_send(BridgeEvent::Notice {
                    text: format!("Failed to open session: {err}"),
                    is_error: true,
                });
            }
            event_tx.try_send(BridgeEvent::BridgeClosed);
            return;
        }
    };

    if *shutdown_rx.borrow() || !emit_session_opened(&client, &startup_warnings, &event_tx).await {
        client.shutdown().await;
        event_tx.try_send(BridgeEvent::BridgeClosed);
        return;
    }

    let (internal_tx, mut internal_rx) =
        mpsc::channel::<InternalTaskDone>(INTERNAL_TASK_CHANNEL_CAPACITY);
    let mut session_epoch: u64 = 1;
    let pr_cache = Arc::new(GhPrCache::new());
    let mut tasks = BridgeTasks::default();
    let mut pending = PendingStreamBatch::default();
    let mut coalesce_tick = tokio::time::interval(STREAM_COALESCE_INTERVAL);
    coalesce_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;

            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                if matches!(cmd, UiCommand::Shutdown) {
                    break;
                }
                if !flush_pending(&mut pending, &event_tx).await {
                    break;
                }
                if !handle_ui_command(
                    cmd,
                    &mut client,
                    &mut strategy,
                    &mut session_epoch,
                    &pr_cache,
                    &mut pending,
                    &mut tasks,
                    &internal_tx,
                    &event_tx,
                )
                .await
                {
                    break;
                }
            }

            maybe_internal = internal_rx.recv() => {
                let Some(done) = maybe_internal else {
                    continue;
                };
                if !handle_internal_task_done(
                    done,
                    session_epoch,
                    &mut client,
                    &mut strategy,
                    &mut tasks,
                    &event_tx,
                )
                .await
                {
                    break;
                }
            }

            maybe_event = client.events().recv() => {
                let Some(event) = maybe_event else {
                    let _ = flush_pending(&mut pending, &event_tx).await;
                    break;
                };
                if !handle_agent_event(event, &mut pending, &mut coalesce_tick, &event_tx).await {
                    break;
                }
            }

            _ = coalesce_tick.tick(), if !pending.is_empty() => {
                if !flush_pending(&mut pending, &event_tx).await {
                    break;
                }
            }
        }
    }

    tasks.abort_all();
    // Never block on `event_tx.send().await` while tearing down: callers may have already
    // dropped their pump task (e.g. during `switch_workspace` or window close).
    for batch in pending.take_events() {
        event_tx.try_send(batch);
    }
    client.shutdown().await;
    event_tx.try_send(BridgeEvent::BridgeClosed);
}

#[allow(clippy::too_many_lines)]
async fn handle_internal_task_done(
    done: InternalTaskDone,
    session_epoch: u64,
    client: &mut Client,
    strategy: &mut LaunchStrategy,
    tasks: &mut BridgeTasks,
    event_tx: &BridgeEventTx,
) -> bool {
    match done {
        InternalTaskDone::ModelsDevFetched { token, result } => {
            if token != tasks.models_token {
                return true;
            }
            tasks.models_sync = None;
            match result {
                Ok(overlay) => {
                    let count = client.host_mut().apply_models_dev_overlay(overlay);
                    if !send_event(event_tx, BridgeEvent::ModelsDevSynced(Ok(count))).await {
                        return false;
                    }
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => send_event(event_tx, BridgeEvent::ModelsDevSynced(Err(err))).await,
            }
        }
        InternalTaskDone::CodeReviewPromptReady {
            epoch,
            session_gen,
            git_gen,
            token,
            request_seq,
            label,
            result,
        } => {
            if epoch != session_epoch
                || session_gen != tasks.session_gen
                || git_gen != tasks.git_gen
                || token != tasks.review_token
            {
                return true;
            }
            tasks.code_review = None;
            match result {
                Ok(prompt) => match client.prompt(prompt).await {
                    Ok(()) => {
                        send_event(event_tx, BridgeEvent::CodeReviewSubmitted { label }).await
                    }
                    Err(err) => {
                        send_event(
                            event_tx,
                            BridgeEvent::CodeReviewFailed {
                                request_seq,
                                error: format!("submission failed: {err}"),
                            },
                        )
                        .await
                    }
                },
                Err(error) => {
                    send_event(
                        event_tx,
                        BridgeEvent::CodeReviewFailed { request_seq, error },
                    )
                    .await
                }
            }
        }
        InternalTaskDone::CompactFinished {
            epoch,
            session_gen,
            token,
            result,
        } => {
            if epoch != session_epoch
                || session_gen != tasks.session_gen
                || token != tasks.compact_token
            {
                return true;
            }
            tasks.compact = None;
            match result {
                Ok(event) => {
                    if !send_event(event_tx, BridgeEvent::CompactionFinished(Ok(()))).await {
                        return false;
                    }
                    if !send_event(event_tx, BridgeEvent::Agent(event)).await {
                        return false;
                    }
                    if let Ok(status) = client.status().await
                        && !send_event(event_tx, BridgeEvent::StatusUpdated(status)).await
                    {
                        return false;
                    }
                    true
                }
                Err(err) => send_event(event_tx, BridgeEvent::CompactionFinished(Err(err))).await,
            }
        }
        InternalTaskDone::PromptPrepared {
            epoch,
            steer,
            result,
        } => {
            if epoch != session_epoch {
                return true;
            }
            let (blocks, warnings) = match result {
                Ok(ok) => ok,
                Err(err) => {
                    return emit_notice(
                        event_tx,
                        format!("Failed to prepare prompt attachments: {err}"),
                        true,
                    )
                    .await;
                }
            };
            for warn in warnings {
                if !emit_notice(event_tx, warn, true).await {
                    return false;
                }
            }
            if blocks.is_empty() {
                if !steer {
                    return emit_notice(event_tx, "Nothing to send.".to_owned(), true).await;
                }
                return true;
            }
            let res = if steer {
                client.steer_blocks(blocks).await
            } else {
                client.prompt_blocks(blocks).await
            };
            if let Err(err) = res {
                return emit_notice(event_tx, format!("Submission failed: {err}"), true).await;
            }
            true
        }
        InternalTaskDone::ModelDiscoveryReady {
            epoch,
            model,
            discovered,
        } => {
            if epoch != session_epoch {
                return true;
            }
            if let Some(entry) = discovered {
                client.host_mut().insert_catalog_entry(entry);
            }
            apply_switch_model(client, strategy, &model, event_tx).await
        }
        InternalTaskDone::ChangesRefreshed {
            epoch,
            from_turn,
            result,
        } => {
            if epoch != session_epoch {
                return true;
            }
            match result {
                Ok(summary) => {
                    send_event(event_tx, BridgeEvent::ChangesUpdated { from_turn, summary }).await
                }
                Err(err) => {
                    emit_notice(event_tx, format!("Failed to load changes: {err}"), true).await
                }
            }
        }
        InternalTaskDone::ChangeDiffReady {
            epoch,
            request_id,
            path,
            result,
        } => {
            if epoch != session_epoch {
                return true;
            }
            send_event(
                event_tx,
                BridgeEvent::ChangeDiffResult {
                    request_id,
                    path,
                    result,
                },
            )
            .await
        }
        InternalTaskDone::ChangeRestoreReady {
            epoch,
            from_turn,
            outcome,
        } => {
            if epoch != session_epoch {
                return true;
            }
            match outcome {
                ChangeRestoreOutcome::Restored { summary, restored } => {
                    if !send_event(event_tx, BridgeEvent::ChangesUpdated { from_turn, summary })
                        .await
                    {
                        return false;
                    }
                    emit_notice(event_tx, format!("Restored {restored} file(s)."), false).await
                }
                ChangeRestoreOutcome::StalePath { summary, message } => {
                    let _ =
                        send_event(event_tx, BridgeEvent::ChangesUpdated { from_turn, summary })
                            .await;
                    emit_notice(event_tx, message, true).await
                }
                ChangeRestoreOutcome::Error(err) => {
                    emit_notice(event_tx, format!("Restore failed: {err}"), true).await
                }
            }
        }
    }
}

async fn apply_switch_model(
    client: &mut Client,
    strategy: &mut LaunchStrategy,
    model: &str,
    event_tx: &BridgeEventTx,
) -> bool {
    match Box::pin(client.switch_model(model)).await {
        Ok(events) => {
            for event in events {
                if !send_event(event_tx, BridgeEvent::Agent(event)).await {
                    return false;
                }
            }
            persist_active_model_default(client, strategy).await;
            if !emit_catalog_updated(client.host(), event_tx).await {
                return false;
            }
            if !emit_config_snapshot(client.host(), event_tx).await {
                return false;
            }
            if let Ok(status) = client.status().await
                && !send_event(event_tx, BridgeEvent::StatusUpdated(status)).await
            {
                return false;
            }
            true
        }
        Err(err) => emit_config_error(event_tx, format!("Failed to switch model: {err}")).await,
    }
}

async fn handle_agent_event(
    event: AgentEvent,
    pending: &mut PendingStreamBatch,
    coalesce_tick: &mut tokio::time::Interval,
    event_tx: &BridgeEventTx,
) -> bool {
    match event {
        AgentEvent::ModelTextDelta { turn_id, delta } => {
            if pending.turn_id.is_some_and(|existing| existing != turn_id)
                && !flush_pending(pending, event_tx).await
            {
                return false;
            }
            if pending.is_empty() {
                pending.first_delta_at = Some(Instant::now());
                coalesce_tick.reset();
            }
            pending.turn_id = Some(turn_id);
            pending.text_delta.push_str(&delta);
            !pending.should_flush_now() || flush_pending(pending, event_tx).await
        }
        AgentEvent::ModelThinkingDelta { turn_id, delta } => {
            if pending.turn_id.is_some_and(|existing| existing != turn_id)
                && !flush_pending(pending, event_tx).await
            {
                return false;
            }
            if pending.is_empty() {
                pending.first_delta_at = Some(Instant::now());
                coalesce_tick.reset();
            }
            pending.turn_id = Some(turn_id);
            pending.thinking_delta.push_str(&delta);
            !pending.should_flush_now() || flush_pending(pending, event_tx).await
        }
        AgentEvent::ModelToolCallDelta {
            turn_id,
            call_id,
            name,
            args_delta,
        } => {
            if pending
                .tool_delta_turn_id
                .is_some_and(|existing| existing != turn_id)
                && !flush_pending(pending, event_tx).await
            {
                return false;
            }
            if pending.is_empty() {
                pending.first_delta_at = Some(Instant::now());
                coalesce_tick.reset();
            }
            pending.push_tool_delta(turn_id, call_id, name, args_delta);
            !pending.should_flush_now() || flush_pending(pending, event_tx).await
        }
        AgentEvent::ToolProgress {
            call_id, message, ..
        } => {
            if pending.is_empty() {
                pending.first_delta_at = Some(Instant::now());
                coalesce_tick.reset();
            }
            pending.push_tool_progress(call_id, &message);
            !pending.should_flush_now() || flush_pending(pending, event_tx).await
        }
        boundary => {
            if !flush_pending(pending, event_tx).await {
                return false;
            }
            send_event(event_tx, BridgeEvent::Agent(boundary)).await
        }
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn handle_ui_command(
    cmd: UiCommand,
    client: &mut Client,
    strategy: &mut LaunchStrategy,
    session_epoch: &mut u64,
    pr_cache: &Arc<GhPrCache>,
    pending: &mut PendingStreamBatch,
    tasks: &mut BridgeTasks,
    internal_tx: &mpsc::Sender<InternalTaskDone>,
    event_tx: &BridgeEventTx,
) -> bool {
    match cmd {
        UiCommand::Prompt { text, attachments } => {
            spawn_prepare_prompt(
                client,
                *session_epoch,
                text,
                attachments,
                false,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::Steer { text, attachments } => {
            spawn_prepare_prompt(
                client,
                *session_epoch,
                text,
                attachments,
                true,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::Cancel => {
            if let Err(err) = client.cancel().await {
                return emit_notice(event_tx, format!("Cancel failed: {err}"), true).await;
            }
            true
        }
        UiCommand::ApproveTool { call_id, decision } => {
            if let Err(err) = client.approve(call_id, decision).await {
                return emit_notice(event_tx, format!("Approval failed: {err}"), true).await;
            }
            true
        }
        UiCommand::AnswerQuestion { call_id, response } => {
            if let Err(err) = client.answer_question(call_id, response).await {
                return emit_notice(event_tx, format!("Answer submission failed: {err}"), true)
                    .await;
            }
            true
        }
        UiCommand::SetPolicyMode { mode } => match Box::pin(client.set_policy_mode(mode)).await {
            Ok(event) => send_event(event_tx, BridgeEvent::Agent(event)).await,
            Err(err) => {
                emit_config_error(event_tx, format!("Failed to set policy mode: {err}")).await
            }
        },
        UiCommand::SetThinking { thinking } => match client.set_thinking(thinking).await {
            Ok(event) => {
                if !send_event(event_tx, BridgeEvent::Agent(event)).await {
                    return false;
                }
                persist_active_thinking_default(client, strategy).await;
                emit_config_snapshot(client.host(), event_tx).await
            }
            Err(err) => {
                emit_config_error(
                    event_tx,
                    format!("Failed to update thinking setting: {err}"),
                )
                .await
            }
        },
        UiCommand::SwitchModel { model } => {
            if let Some(discovery_task) = maybe_spawn_gateway_model_discovery(
                client.host(),
                *session_epoch,
                &model,
                internal_tx,
            ) {
                BridgeTasks::replace(&mut tasks.model_switch, discovery_task);
                true
            } else {
                apply_switch_model(client, strategy, &model, event_tx).await
            }
        }
        UiCommand::Compact { instructions } => {
            if tasks.compact.as_ref().is_some_and(|h| !h.is_finished()) {
                return true;
            }
            match client.handle().start_compact_confirmed(instructions).await {
                Ok(pending_compact) => {
                    if !send_event(event_tx, BridgeEvent::CompactionStarted).await {
                        return false;
                    }
                    let done_tx = internal_tx.clone();
                    let epoch = *session_epoch;
                    let session_gen = tasks.session_gen;
                    let token = tasks.next_compact_token();
                    tasks.compact = Some(tokio::spawn(async move {
                        let result = pending_compact.wait().await.map_err(|err| err.to_string());
                        let _ = done_tx
                            .send(InternalTaskDone::CompactFinished {
                                epoch,
                                session_gen,
                                token,
                                result,
                            })
                            .await;
                    }));
                    true
                }
                Err(err) => {
                    send_event(
                        event_tx,
                        BridgeEvent::CompactionFinished(Err(err.to_string())),
                    )
                    .await
                }
            }
        }
        UiCommand::RenameSession { title } => match client.rename(title).await {
            Ok(Some(renamed)) => {
                send_event(
                    event_tx,
                    BridgeEvent::Agent(AgentEvent::SessionRenamed { title: renamed }),
                )
                .await
            }
            Ok(None) => true,
            Err(err) => {
                emit_notice(event_tx, format!("Failed to rename session: {err}"), true).await
            }
        },
        UiCommand::SwitchSession { target } => {
            handle_switch_session(
                client,
                strategy,
                target,
                session_epoch,
                pending,
                tasks,
                event_tx,
            )
            .await
        }
        UiCommand::Fork { target } => match client.fork(target).await {
            Ok(new_head_id) => {
                *session_epoch = session_epoch.wrapping_add(1);
                tasks.abort_all();
                pending.clear();
                if !emit_session_opened(client, &[], event_tx).await {
                    return false;
                }
                if !send_event(
                    event_tx,
                    BridgeEvent::Agent(AgentEvent::SessionForked {
                        from_entry_id: target,
                        new_head_id,
                    }),
                )
                .await
                {
                    return false;
                }
                if let Ok(points) = client.handle().rewind_points().await
                    && !send_event(event_tx, BridgeEvent::RewindPointsUpdated(points)).await
                {
                    return false;
                }
                true
            }
            Err(err) => emit_notice(event_tx, format!("Fork failed: {err}"), true).await,
        },
        UiCommand::RefreshChanges { from_turn } => {
            let from = from_turn.max(1);
            let inspector = client.host().detached_changes_inspector();
            let done_tx = internal_tx.clone();
            let epoch = *session_epoch;
            BridgeTasks::replace(
                &mut tasks.changes_refresh,
                tokio::spawn(async move {
                    let result = inspector
                        .changes(from)
                        .await
                        .map(|report| report_to_changes_summary(&report))
                        .map_err(|err| err.to_string());
                    let _ = done_tx
                        .send(InternalTaskDone::ChangesRefreshed {
                            epoch,
                            from_turn: from,
                            result,
                        })
                        .await;
                }),
            );
            true
        }
        UiCommand::PreviewChangeDiff { from_turn, index } => {
            spawn_preview_change_diff(
                client,
                *session_epoch,
                0,
                from_turn.max(1),
                index,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::PreviewChangeDiffWithId {
            request_id,
            from_turn,
            index,
        } => {
            spawn_preview_change_diff(
                client,
                *session_epoch,
                request_id,
                from_turn.max(1),
                index,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::RestoreChange {
            from_turn,
            index,
            expected_path,
        } => {
            let from = from_turn.max(1);
            let inspector = client.host().detached_changes_inspector();
            let done_tx = internal_tx.clone();
            let epoch = *session_epoch;
            BridgeTasks::replace(
                &mut tasks.change_restore,
                tokio::spawn(async move {
                    let outcome =
                        run_restore_change_detached(&inspector, from, index, expected_path).await;
                    let _ = done_tx
                        .send(InternalTaskDone::ChangeRestoreReady {
                            epoch,
                            from_turn: from,
                            outcome,
                        })
                        .await;
                }),
            );
            true
        }
        UiCommand::Rewind {
            point,
            restore_files,
        } => {
            let planned_restores = if restore_files {
                client
                    .changes(point.turn_index.max(1))
                    .await
                    .ok()
                    .map_or(0, |r| {
                        r.rows
                            .iter()
                            .filter(|row| matches!(row.status, WorkspaceChangeStatus::Ready))
                            .count()
                    })
            } else {
                0
            };
            match Box::pin(client.rewind(&point, restore_files)).await {
                Ok(_parent) => {
                    *session_epoch = session_epoch.wrapping_add(1);
                    tasks.abort_all();
                    pending.clear();
                    if !emit_session_opened(client, &[], event_tx).await {
                        return false;
                    }
                    let prefill_input =
                        (!point.raw_input.trim().is_empty()).then(|| point.raw_input.clone());
                    if !send_event(
                        event_tx,
                        BridgeEvent::RewindCompleted {
                            prefill_input,
                            restored_files: planned_restores,
                        },
                    )
                    .await
                    {
                        return false;
                    }
                    if let Ok(points) = client.handle().rewind_points().await
                        && !send_event(event_tx, BridgeEvent::RewindPointsUpdated(points)).await
                    {
                        return false;
                    }
                    if let Ok(report) = client.changes(1).await
                        && !send_event(
                            event_tx,
                            BridgeEvent::ChangesUpdated {
                                from_turn: 1,
                                summary: report_to_changes_summary(&report),
                            },
                        )
                        .await
                    {
                        return false;
                    }
                    true
                }
                Err(err) => emit_notice(event_tx, format!("Rewind failed: {err}"), true).await,
            }
        }
        UiCommand::ForgetRestore => match client.forget_restore().await {
            Ok(()) => {
                if let Ok(report) = client.changes(1).await
                    && !send_event(
                        event_tx,
                        BridgeEvent::ChangesUpdated {
                            from_turn: 1,
                            summary: report_to_changes_summary(&report),
                        },
                    )
                    .await
                {
                    return false;
                }
                emit_notice(
                    event_tx,
                    "Cleared pending file-restore recovery checkpoint.",
                    false,
                )
                .await
            }
            Err(err) => {
                emit_notice(
                    event_tx,
                    format!("Failed to clear restore checkpoint: {err}"),
                    true,
                )
                .await
            }
        },
        UiCommand::RefreshStatus => match client.status().await {
            Ok(status) => send_event(event_tx, BridgeEvent::StatusUpdated(status)).await,
            Err(err) => {
                emit_notice(
                    event_tx,
                    format!("Failed to fetch session status: {err}"),
                    true,
                )
                .await
            }
        },
        UiCommand::RefreshRewindPoints => match client.handle().rewind_points().await {
            Ok(points) => send_event(event_tx, BridgeEvent::RewindPointsUpdated(points)).await,
            Err(err) => {
                emit_notice(
                    event_tx,
                    format!("Failed to fetch rewind points: {err}"),
                    true,
                )
                .await
            }
        },
        UiCommand::RefreshCatalog => emit_catalog_updated(client.host(), event_tx).await,
        UiCommand::ClearSessionApprovals => match client.clear_approvals().await {
            Ok(cleared_count) => {
                send_event(
                    event_tx,
                    BridgeEvent::Agent(AgentEvent::SessionApprovalsCleared { cleared_count }),
                )
                .await
            }
            Err(err) => {
                emit_config_error(
                    event_tx,
                    format!("Failed to clear session approvals: {err}"),
                )
                .await
            }
        },
        UiCommand::ReloadConfig { trust_project } => {
            match Box::pin(client.reload_config(trust_project)).await {
                Ok(report) => {
                    for warn in report.warnings {
                        tracing::warn!(warning = %warn, "config reload warning");
                    }
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    if !emit_config_snapshot(client.host(), event_tx).await {
                        return false;
                    }
                    if let Ok(status) = client.status().await
                        && !send_event(event_tx, BridgeEvent::StatusUpdated(status)).await
                    {
                        return false;
                    }
                    true
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Config reload failed: {err}")).await
                }
            }
        }
        UiCommand::SaveProviderAuth { update } => {
            match Box::pin(client.save_provider_auth(update)).await {
                Ok(message) => {
                    strategy.remember_active_model(client.host().config());
                    let provider_ready = client.host().provider_ready();
                    if !send_event(
                        event_tx,
                        BridgeEvent::AuthSaved {
                            message,
                            provider_ready,
                        },
                    )
                    .await
                    {
                        return false;
                    }
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => {
                    emit_config_error(
                        event_tx,
                        format!("Failed to save provider credentials: {err}"),
                    )
                    .await
                }
            }
        }
        UiCommand::RemoveProviderAuth { provider_id } => {
            match Box::pin(client.remove_provider_auth(&provider_id)).await {
                Ok(removed) => {
                    strategy.remember_active_model(client.host().config());
                    let provider_ready = client.host().provider_ready();
                    let message = if removed {
                        format!("Removed credentials for '{provider_id}'.")
                    } else {
                        format!("No saved credentials found for '{provider_id}'.")
                    };
                    if !send_event(
                        event_tx,
                        BridgeEvent::AuthSaved {
                            message,
                            provider_ready,
                        },
                    )
                    .await
                    {
                        return false;
                    }
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => {
                    emit_config_error(
                        event_tx,
                        format!("Failed to remove provider credentials: {err}"),
                    )
                    .await
                }
            }
        }
        UiCommand::ProbeProvider {
            provider_id,
            base_url,
            api_key,
            protocol,
        } => {
            let task = spawn_provider_probe(
                client.host(),
                &provider_id,
                base_url.as_deref(),
                api_key,
                protocol,
                event_tx.clone(),
            );
            BridgeTasks::replace(&mut tasks.probe, task);
            true
        }
        UiCommand::AddPermissionRule { rule } => {
            match Box::pin(client.add_permission_rule(rule)).await {
                Ok(_message) => {
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to add permission rule: {err}"))
                        .await
                }
            }
        }
        UiCommand::RemovePermissionRule { selector } => {
            match Box::pin(client.remove_permission_rule(&selector)).await {
                Ok(_message) => {
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to remove permission rule: {err}"))
                        .await
                }
            }
        }
        UiCommand::UpdateSandboxPolicy { update } => {
            match Box::pin(client.update_sandbox_policy(update)).await {
                Ok(_message) => {
                    if !emit_config_snapshot(client.host(), event_tx).await {
                        return false;
                    }
                    if let Ok(status) = client.status().await
                        && !send_event(event_tx, BridgeEvent::StatusUpdated(status)).await
                    {
                        return false;
                    }
                    true
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to update sandbox policy: {err}"))
                        .await
                }
            }
        }
        UiCommand::RefreshConfig => {
            if !emit_catalog_updated(client.host(), event_tx).await {
                return false;
            }
            emit_config_snapshot(client.host(), event_tx).await
        }
        UiCommand::RefreshContext => match Box::pin(client.refresh_context()).await {
            Ok(_report) => emit_config_snapshot(client.host(), event_tx).await,
            Err(err) => emit_config_error(event_tx, format!("Context refresh failed: {err}")).await,
        },
        UiCommand::SaveApprovalConfig { config } => {
            match Box::pin(client.host_mut().save_approval_config(*config)).await {
                Ok(_message) => emit_config_snapshot(client.host(), event_tx).await,
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to save approval config: {err}"))
                        .await
                }
            }
        }
        UiCommand::RemoveApproverProfile { name } => {
            match Box::pin(client.host_mut().remove_approver_profile(&name)).await {
                Ok(_removed) => emit_config_snapshot(client.host(), event_tx).await,
                Err(err) => {
                    emit_config_error(
                        event_tx,
                        format!("Failed to remove approver profile: {err}"),
                    )
                    .await
                }
            }
        }
        UiCommand::TestApprover { target } => {
            let task = spawn_approver_test(client.host(), *target, event_tx.clone());
            BridgeTasks::replace(&mut tasks.approver_test, task);
            true
        }
        UiCommand::UpsertCustomModel {
            id,
            previous_id,
            config,
        } => {
            match Box::pin(client.host_mut().upsert_custom_model_with_rename(
                id,
                previous_id.as_deref(),
                *config,
            ))
            .await
            {
                Ok(_message) => {
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to save custom model: {err}")).await
                }
            }
        }
        UiCommand::RemoveCustomModel { id } => {
            match Box::pin(client.host_mut().remove_custom_model(&id)).await {
                Ok(_removed) => {
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    emit_config_snapshot(client.host(), event_tx).await
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to remove custom model: {err}"))
                        .await
                }
            }
        }
        UiCommand::SaveDefaultSettings { patch } => {
            let desired_provider = patch
                .provider
                .as_deref()
                .map(normalize_provider_id)
                .filter(|s| !s.is_empty());
            let desired_model = patch
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let desired_effort = patch
                .effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            match Box::pin(client.host_mut().save_default_settings(*patch)).await {
                Ok(_message) => {
                    if let Some(model) = desired_model {
                        let current_provider = normalize_provider_id(
                            &client.host().config().catalog_entry.provider_id,
                        );
                        let current_model = client.host().config().model_id.as_str();
                        let provider_differs = desired_provider
                            .as_deref()
                            .is_some_and(|p| p != current_provider);
                        if model != current_model || provider_differs {
                            let spec = match desired_provider.as_deref() {
                                Some(pid) if !model.starts_with(&format!("{pid}/")) => {
                                    format!("{pid}/{model}")
                                }
                                _ => model,
                            };
                            match Box::pin(client.switch_model(&spec)).await {
                                Ok(events) => {
                                    for event in events {
                                        if !send_event(event_tx, BridgeEvent::Agent(event)).await {
                                            return false;
                                        }
                                    }
                                    strategy.remember_active_model(client.host().config());
                                }
                                Err(err) => {
                                    tracing::debug!(
                                        %err,
                                        spec,
                                        "saved default model was not applied to active session"
                                    );
                                }
                            }
                        }
                    }
                    if let Some(eff) = desired_effort
                        && let Ok(thinking) = parse_thinking_spec(&eff)
                        && client.runtime_state().thinking != thinking
                    {
                        match client.set_thinking(thinking).await {
                            Ok(event) => {
                                if !send_event(event_tx, BridgeEvent::Agent(event)).await {
                                    return false;
                                }
                                strategy.remember_active_thinking(&client.host().config().thinking);
                            }
                            Err(err) => {
                                tracing::debug!(
                                    %err,
                                    eff,
                                    "saved default effort was not applied to active session"
                                );
                            }
                        }
                    }
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    if !emit_config_snapshot(client.host(), event_tx).await {
                        return false;
                    }
                    if let Ok(status) = client.status().await
                        && !send_event(event_tx, BridgeEvent::StatusUpdated(status)).await
                    {
                        return false;
                    }
                    true
                }
                Err(err) => {
                    emit_config_error(event_tx, format!("Failed to save default settings: {err}"))
                        .await
                }
            }
        }
        UiCommand::SyncModelsDev => {
            let cache_path = client.host().config().cache_path.clone();
            let done_tx = internal_tx.clone();
            let token = tasks.next_models_token();
            BridgeTasks::replace(
                &mut tasks.models_sync,
                tokio::spawn(async move {
                    let result = fetch_and_cache_catalog(&cache_path)
                        .await
                        .map_err(|err| err.to_string());
                    let _ = done_tx
                        .send(InternalTaskDone::ModelsDevFetched { token, result })
                        .await;
                }),
            );
            true
        }
        UiCommand::SaveRuntimePreferences { patch } => {
            match Box::pin(client.host_mut().save_runtime_preferences(*patch)).await {
                Ok(_message) => {
                    if !emit_catalog_updated(client.host(), event_tx).await {
                        return false;
                    }
                    if !emit_config_snapshot(client.host(), event_tx).await {
                        return false;
                    }
                    if let Ok(status) = client.status().await
                        && !send_event(event_tx, BridgeEvent::StatusUpdated(status)).await
                    {
                        return false;
                    }
                    true
                }
                Err(err) => {
                    emit_config_error(
                        event_tx,
                        format!("Failed to save runtime preferences: {err}"),
                    )
                    .await
                }
            }
        }
        UiCommand::RefreshGitOverview => {
            spawn_git_overview_refresh(client, pr_cache, false, tasks, event_tx);
            true
        }
        UiCommand::RefreshGitOverviewForce => {
            spawn_git_overview_refresh(client, pr_cache, true, tasks, event_tx);
            true
        }
        UiCommand::SwitchGitBranch { name, create } => {
            // Abort any in-flight Git refresh, diff preview, PR creation, or review prompt from
            // the previous branch so stale responses cannot overwrite the new branch state.
            tasks.abort_git_dependent();
            let ws = client.host().workspace_root().to_path_buf();
            let tx = event_tx.clone();
            let cache = Arc::clone(pr_cache);
            BridgeTasks::replace(
                &mut tasks.git_refresh,
                tokio::spawn(async move {
                    cache.invalidate().await;
                    let result = git_ops::switch_local_branch(&ws, name, create).await;
                    let switched = result.is_ok();
                    if !send_event(&tx, BridgeEvent::GitBranchFinished(result)).await {
                        return;
                    }
                    if !switched {
                        return;
                    }
                    let (base, pr) = tokio::join!(
                        git_ops::detect_default_base_branch(&ws),
                        git_ops::query_github_pr_cached(&ws, &cache, true),
                    );
                    let _ = tx.send(BridgeEvent::GitBaseBranchDetected(base)).await;
                    let _ = tx.send(BridgeEvent::GitPrUpdated(pr)).await;
                }),
            );
            true
        }
        UiCommand::LoadGitFileDiff { path, staged } => {
            spawn_git_file_diff(client, 0, path, staged, tasks, event_tx);
            true
        }
        UiCommand::LoadGitFileDiffWithId {
            request_id,
            path,
            staged,
        } => {
            spawn_git_file_diff(client, request_id, path, staged, tasks, event_tx);
            true
        }
        UiCommand::LoadGitCommitDiff { sha } => {
            spawn_git_commit_diff(client, 0, sha, tasks, event_tx);
            true
        }
        UiCommand::LoadGitCommitDiffWithId { request_id, sha } => {
            spawn_git_commit_diff(client, request_id, sha, tasks, event_tx);
            true
        }
        UiCommand::LoadGitBranchDiff {
            request_id,
            base_ref,
        } => {
            let ws = client.host().workspace_root().to_path_buf();
            let tx = event_tx.clone();
            BridgeTasks::replace(
                &mut tasks.git_diff,
                tokio::spawn(async move {
                    let result = git_ops::load_git_branch_diff(&ws, &base_ref).await;
                    let title = format!("{base_ref}...HEAD");
                    let _ = tx
                        .send(BridgeEvent::GitDiffResult {
                            request_id,
                            title,
                            staged: None,
                            result,
                        })
                        .await;
                }),
            );
            true
        }
        UiCommand::GitStageFile { path } => {
            spawn_git_action(
                client,
                pr_cache,
                "stage",
                tasks,
                event_tx,
                move |ws| async move { git_ops::stage_file(&ws, &path).await },
            );
            true
        }
        UiCommand::GitUnstageFile { path } => {
            spawn_git_action(
                client,
                pr_cache,
                "unstage",
                tasks,
                event_tx,
                move |ws| async move { git_ops::unstage_file(&ws, &path).await },
            );
            true
        }
        UiCommand::GitStageAll => {
            spawn_git_action(
                client,
                pr_cache,
                "stage_all",
                tasks,
                event_tx,
                move |ws| async move { git_ops::stage_all(&ws).await },
            );
            true
        }
        UiCommand::GitUnstageAll => {
            spawn_git_action(
                client,
                pr_cache,
                "unstage_all",
                tasks,
                event_tx,
                move |ws| async move { git_ops::unstage_all(&ws).await },
            );
            true
        }
        UiCommand::GitDiscardFile { path } => {
            spawn_git_action(
                client,
                pr_cache,
                "discard",
                tasks,
                event_tx,
                move |ws| async move { git_ops::discard_file(&ws, &path).await },
            );
            true
        }
        UiCommand::GitCommit { message } => {
            spawn_git_action(
                client,
                pr_cache,
                "commit",
                tasks,
                event_tx,
                move |ws| async move { git_ops::commit(&ws, &message).await },
            );
            true
        }
        UiCommand::GitPush => {
            tasks.abort_git_dependent();
            let ws = client.host().workspace_root().to_path_buf();
            let tx = event_tx.clone();
            let cache = Arc::clone(pr_cache);
            BridgeTasks::replace(
                &mut tasks.git_action,
                tokio::spawn(async move {
                    cache.invalidate().await;
                    let result = git_ops::push(&ws).await;
                    let ok = result.is_ok();
                    let _ = tx
                        .send(BridgeEvent::GitActionFinished {
                            action: "push".to_owned(),
                            result,
                        })
                        .await;
                    if ok {
                        let pr = git_ops::query_github_pr_cached(&ws, &cache, true).await;
                        let _ = tx.send(BridgeEvent::GitPrUpdated(pr)).await;
                    }
                }),
            );
            true
        }
        UiCommand::CreateGitHubPr {
            title,
            body,
            base,
            draft,
        } => {
            let ws = client.host().workspace_root().to_path_buf();
            let tx = event_tx.clone();
            let cache = Arc::clone(pr_cache);
            BridgeTasks::replace(
                &mut tasks.pr_create,
                tokio::spawn(async move {
                    let result =
                        git_ops::create_github_pr(&ws, &title, &body, base.as_deref(), draft).await;
                    let ok = result.is_ok();
                    let _ = tx.send(BridgeEvent::PrCreated(result)).await;
                    if ok {
                        cache.invalidate().await;
                        let (overview, base_ref) = tokio::join!(
                            git_ops::local_overview(&ws),
                            git_ops::detect_default_base_branch(&ws),
                        );
                        let is_repo = overview.is_git_repo;
                        let _ = tx.send(BridgeEvent::GitOverviewUpdated(overview)).await;
                        let _ = tx.send(BridgeEvent::GitBaseBranchDetected(base_ref)).await;
                        if is_repo {
                            let pr = git_ops::query_github_pr_cached(&ws, &cache, true).await;
                            let _ = tx.send(BridgeEvent::GitPrUpdated(pr)).await;
                        }
                    }
                }),
            );
            true
        }
        UiCommand::RunCodeReview {
            scope,
            instructions,
        } => {
            spawn_code_review(
                client,
                *session_epoch,
                0,
                scope,
                instructions,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::RunCodeReviewWithSeq {
            scope,
            instructions,
            request_seq,
        } => {
            spawn_code_review(
                client,
                *session_epoch,
                request_seq,
                scope,
                instructions,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::ReviewCommit {
            sha,
            instructions,
            request_seq,
        } => {
            spawn_code_review(
                client,
                *session_epoch,
                request_seq,
                ReviewScope::Commit(sha),
                instructions,
                tasks,
                internal_tx,
            );
            true
        }
        UiCommand::RefreshBgJobs => {
            let jobs: Vec<BgJobView> = client
                .host()
                .bg_shells()
                .list_summaries()
                .await
                .into_iter()
                .map(BgJobView::from)
                .collect();
            send_event(event_tx, BridgeEvent::BgJobsUpdated(jobs)).await
        }
        UiCommand::PeekBgJob { job_id, max_bytes } => {
            let limit = max_bytes.clamp(256, 256 * 1024);
            match client.host().bg_shells().peek_output(&job_id, limit).await {
                Ok((stdout, stderr)) => {
                    send_event(
                        event_tx,
                        BridgeEvent::BgJobOutputLoaded {
                            job_id,
                            stdout,
                            stderr,
                        },
                    )
                    .await
                }
                Err(err) => {
                    emit_notice(
                        event_tx,
                        format!("Failed to peek background job '{job_id}': {err}"),
                        true,
                    )
                    .await
                }
            }
        }
        UiCommand::StopBgJob { job_id } => {
            match client.host().bg_shells().stop_job(&job_id).await {
                Ok(_) => {
                    let jobs: Vec<BgJobView> = client
                        .host()
                        .bg_shells()
                        .list_summaries()
                        .await
                        .into_iter()
                        .map(BgJobView::from)
                        .collect();
                    if !send_event(event_tx, BridgeEvent::BgJobsUpdated(jobs)).await {
                        return false;
                    }
                    emit_notice(
                        event_tx,
                        format!("Stopped background job '{job_id}'."),
                        false,
                    )
                    .await
                }
                Err(err) => {
                    emit_notice(
                        event_tx,
                        format!("Failed to stop background job '{job_id}': {err}"),
                        true,
                    )
                    .await
                }
            }
        }
        UiCommand::Shutdown => false,
    }
}

async fn handle_switch_session(
    client: &mut Client,
    strategy: &LaunchStrategy,
    target: Option<SessionId>,
    session_epoch: &mut u64,
    pending: &mut PendingStreamBatch,
    tasks: &mut BridgeTasks,
    event_tx: &BridgeEventTx,
) -> bool {
    let active_entry = client.host().config().catalog_entry.clone();
    let active_budget = client.host().config().budget;
    let active_max_tokens = client.host().config().max_tokens;
    let (mut next_launch, warnings) = match strategy.build_switch_launch(client.host()).await {
        Ok(built) => built,
        Err(err) => {
            return emit_notice(
                event_tx,
                format!("Failed to prepare session switch: {err}"),
                true,
            )
            .await;
        }
    };
    // Preserve dynamically discovered gateway model capabilities/pricing across session switches
    // (both New Chat and resuming another session bound to the same gateway model) when the
    // freshly loaded launch resolves to the same `(provider_id, model_id)` not in static catalog.
    if next_launch.config.catalog_entry.provider_id == active_entry.provider_id
        && next_launch.config.model_id == active_entry.model_id
        && let Some(catalog) = next_launch.options.catalog.as_mut()
        && catalog
            .lookup(Some(&active_entry.provider_id), &active_entry.model_id)
            .is_none()
    {
        catalog.insert(active_entry.clone());
        next_launch.config.catalog_entry = active_entry;
        next_launch.config.budget = active_budget;
        next_launch.config.max_tokens = active_max_tokens;
    }

    match Box::pin(client.switch_session(next_launch, target)).await {
        Ok(()) => {
            *session_epoch = session_epoch.wrapping_add(1);
            tasks.abort_all();
            pending.clear();
            emit_session_opened(client, &warnings, event_tx).await
        }
        Err(err) => {
            if let Some(session_id) = extract_session_busy(&err) {
                send_event(
                    event_tx,
                    BridgeEvent::SessionBusy {
                        session_id,
                        message: format_session_busy_message(session_id),
                    },
                )
                .await
            } else {
                emit_notice(event_tx, format!("Failed to switch session: {err}"), true).await
            }
        }
    }
}

fn spawn_prepare_prompt(
    client: &Client,
    epoch: u64,
    text: String,
    attachments: Vec<AttachmentDraft>,
    steer: bool,
    tasks: &mut BridgeTasks,
    internal_tx: &mpsc::Sender<InternalTaskDone>,
) {
    let workspace_root = client.host().workspace_root().to_path_buf();
    let done_tx = internal_tx.clone();
    tasks.push_prompt_task(tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            build_user_content_blocks(&text, &attachments, &workspace_root)
        })
        .await
        .map_err(|err| err.to_string());
        let _ = done_tx
            .send(InternalTaskDone::PromptPrepared {
                epoch,
                steer,
                result,
            })
            .await;
    }));
}

fn maybe_spawn_gateway_model_discovery(
    host: &NativeHost,
    epoch: u64,
    model_spec: &str,
    internal_tx: &mpsc::Sender<InternalTaskDone>,
) -> Option<JoinHandle<()>> {
    let trimmed = model_spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cfg = host.config();
    if cfg.base_url.is_none() || cfg.catalog_entry.protocol == WireProtocol::AnthropicMessages {
        return None;
    }
    let catalog = host.catalog()?;
    if catalog.lookup(None, trimmed).is_some() {
        return None;
    }
    if let Some((provider, id)) = trimmed.split_once('/') {
        let norm = normalize_provider_id(provider.trim());
        if catalog.lookup(Some(&norm), id.trim()).is_some() {
            return None;
        }
    }
    // Model is not in the local catalog and a non-Anthropic custom gateway base URL is configured:
    // probe gateway metadata off the actor loop so Cancel/Approve stay responsive.
    let mut probe_entry = cfg.catalog_entry.clone();
    trimmed
        .split_once('/')
        .map_or(trimmed, |(_, id)| id.trim())
        .clone_into(&mut probe_entry.model_id);
    let api_key = cfg.api_key.clone();
    let model_owned = trimmed.to_owned();
    let done_tx = internal_tx.clone();
    Some(tokio::spawn(async move {
        let discovered = discover_gateway_model(&probe_entry, api_key.as_deref())
            .await
            .ok()
            .flatten();
        let _ = done_tx
            .send(InternalTaskDone::ModelDiscoveryReady {
                epoch,
                model: model_owned,
                discovered,
            })
            .await;
    }))
}

fn spawn_preview_change_diff(
    client: &Client,
    epoch: u64,
    request_id: u64,
    from_turn: usize,
    index: usize,
    tasks: &mut BridgeTasks,
    internal_tx: &mpsc::Sender<InternalTaskDone>,
) {
    let inspector = client.host().detached_changes_inspector();
    let done_tx = internal_tx.clone();
    BridgeTasks::replace(
        &mut tasks.change_diff,
        tokio::spawn(async move {
            let (path, result) = match inspector.preview_restore(from_turn, index).await {
                Ok(report) => {
                    let path = report.rows.first().map_or_else(
                        || format!("#{index}"),
                        |row| row.change.edit.path.display().to_string(),
                    );
                    (path, Ok(report.diff.unwrap_or_default()))
                }
                Err(err) => (format!("#{index}"), Err(err.to_string())),
            };
            let _ = done_tx
                .send(InternalTaskDone::ChangeDiffReady {
                    epoch,
                    request_id,
                    path,
                    result,
                })
                .await;
        }),
    );
}

async fn run_restore_change_detached(
    inspector: &medal_bootstrap::client::DetachedChangesInspector,
    from_turn: usize,
    index: Option<usize>,
    expected_path: Option<PathBuf>,
) -> ChangeRestoreOutcome {
    if let (Some(idx), Some(expected)) = (index, expected_path.as_ref()) {
        match inspector.changes(from_turn).await {
            Ok(current) => {
                let actual = idx
                    .checked_sub(1)
                    .and_then(|pos| current.rows.get(pos))
                    .map(|row| &row.change.edit.path);
                if actual != Some(expected) {
                    return ChangeRestoreOutcome::StalePath {
                        summary: report_to_changes_summary(&current),
                        message: format!(
                            "Restore cancelled: tracked file list changed before restoring '{}'. Please review and retry.",
                            expected.display()
                        ),
                    };
                }
            }
            Err(err) => {
                return ChangeRestoreOutcome::Error(format!(
                    "failed to verify file before restore: {err}"
                ));
            }
        }
    }

    match inspector.restore(from_turn, index).await {
        Ok(report) => {
            let restored = report.restored;
            let summary = if index.is_some() {
                match inspector.changes(from_turn).await {
                    Ok(full_report) => {
                        let mut s = report_to_changes_summary(&full_report);
                        s.restored_count = restored;
                        s
                    }
                    Err(_) => report_to_changes_summary(&report),
                }
            } else {
                report_to_changes_summary(&report)
            };
            ChangeRestoreOutcome::Restored { summary, restored }
        }
        Err(err) => ChangeRestoreOutcome::Error(err.to_string()),
    }
}

fn spawn_git_overview_refresh(
    client: &Client,
    pr_cache: &Arc<GhPrCache>,
    force_pr: bool,
    tasks: &mut BridgeTasks,
    event_tx: &BridgeEventTx,
) {
    let ws = client.host().workspace_root().to_path_buf();
    let tx = event_tx.clone();
    let cache = Arc::clone(pr_cache);
    BridgeTasks::replace(
        &mut tasks.git_refresh,
        tokio::spawn(async move {
            let (overview, base_branch) = tokio::join!(
                git_ops::local_overview(&ws),
                git_ops::detect_default_base_branch(&ws),
            );
            let has_git = overview.is_git_repo;
            if !send_event(&tx, BridgeEvent::GitOverviewUpdated(overview)).await {
                return;
            }
            if !send_event(&tx, BridgeEvent::GitBaseBranchDetected(base_branch)).await || !has_git {
                return;
            }
            let pr = git_ops::query_github_pr_cached(&ws, &cache, force_pr).await;
            let _ = tx.send(BridgeEvent::GitPrUpdated(pr)).await;
        }),
    );
}

fn spawn_git_file_diff(
    client: &Client,
    request_id: u64,
    path: String,
    staged: bool,
    tasks: &mut BridgeTasks,
    event_tx: &BridgeEventTx,
) {
    let ws = client.host().workspace_root().to_path_buf();
    let tx = event_tx.clone();
    BridgeTasks::replace(
        &mut tasks.git_diff,
        tokio::spawn(async move {
            let result = git_ops::load_git_file_diff(&ws, &path, staged).await;
            let _ = tx
                .send(BridgeEvent::GitDiffResult {
                    request_id,
                    title: path,
                    staged: Some(staged),
                    result,
                })
                .await;
        }),
    );
}

fn spawn_git_commit_diff(
    client: &Client,
    request_id: u64,
    sha: String,
    tasks: &mut BridgeTasks,
    event_tx: &BridgeEventTx,
) {
    let ws = client.host().workspace_root().to_path_buf();
    let tx = event_tx.clone();
    BridgeTasks::replace(
        &mut tasks.git_diff,
        tokio::spawn(async move {
            let result = git_ops::load_git_commit_diff(&ws, &sha).await;
            let short: String = sha.chars().take(10).collect();
            let _ = tx
                .send(BridgeEvent::GitDiffResult {
                    request_id,
                    title: format!("commit {short}"),
                    staged: None,
                    result,
                })
                .await;
        }),
    );
}

fn spawn_git_action<F, Fut>(
    client: &Client,
    pr_cache: &Arc<GhPrCache>,
    action: &'static str,
    tasks: &mut BridgeTasks,
    event_tx: &BridgeEventTx,
    op: F,
) where
    F: FnOnce(PathBuf) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<crate::runtime::protocol::GitOverviewView, String>>
        + Send
        + 'static,
{
    tasks.abort_git_dependent();
    let ws = client.host().workspace_root().to_path_buf();
    let tx = event_tx.clone();
    let cache = Arc::clone(pr_cache);
    BridgeTasks::replace(
        &mut tasks.git_action,
        tokio::spawn(async move {
            let result = op(ws.clone()).await;
            let is_repo = result.as_ref().is_ok_and(|ov| ov.is_git_repo);
            let _ = tx
                .send(BridgeEvent::GitActionFinished {
                    action: action.to_owned(),
                    result,
                })
                .await;
            if is_repo {
                let pr = git_ops::query_github_pr_cached(&ws, &cache, false).await;
                let _ = tx.send(BridgeEvent::GitPrUpdated(pr)).await;
            }
        }),
    );
}

fn spawn_code_review(
    client: &Client,
    epoch: u64,
    request_seq: u64,
    scope: ReviewScope,
    instructions: Option<String>,
    tasks: &mut BridgeTasks,
    internal_tx: &mpsc::Sender<InternalTaskDone>,
) {
    let ws = client.host().workspace_root().to_path_buf();
    let label = format!("Code review: {}", scope.display_label());
    let done_tx = internal_tx.clone();
    let session_gen = tasks.session_gen;
    let git_gen = tasks.git_gen;
    let token = tasks.next_review_token();
    BridgeTasks::replace(
        &mut tasks.code_review,
        tokio::spawn(async move {
            let result =
                git_ops::build_code_review_prompt(&ws, scope, instructions.as_deref()).await;
            let _ = done_tx
                .send(InternalTaskDone::CodeReviewPromptReady {
                    epoch,
                    session_gen,
                    git_gen,
                    token,
                    request_seq,
                    label,
                    result,
                })
                .await;
        }),
    );
}

struct ResolvedProbeRequest {
    provider_id: String,
    base_url: String,
    protocol: WireProtocol,
    api_key: Option<String>,
}

fn prepare_probe_request(
    host: &NativeHost,
    provider_id: &str,
    base_url: Option<&str>,
    api_key: Option<String>,
    protocol: Option<WireProtocol>,
) -> Result<ResolvedProbeRequest, String> {
    let norm = normalize_provider_id(provider_id);
    if norm.is_empty() {
        return Err("Provider ID must not be empty.".to_owned());
    }

    let saved_cred = host
        .auth_store()
        .and_then(|store| store.get(&norm))
        .cloned();
    let catalog_entry = host.catalog().and_then(|catalog| {
        catalog
            .list_entries(Some(&norm))
            .into_iter()
            .next()
            .cloned()
    });

    let explicit_url = validate_http_url(base_url).map_err(|err| err.to_string())?;
    let effective_base_url = explicit_url
        .or_else(|| {
            saved_cred
                .as_ref()
                .and_then(|c| c.base_url().map(str::to_owned))
        })
        .or_else(|| catalog_entry.as_ref().and_then(|e| e.base_url.clone()))
        .or_else(|| default_probe_base_url(&norm).map(str::to_owned))
        .ok_or_else(|| format!("Base URL is required to probe provider '{norm}'."))?;

    let endpoint_trimmed = effective_base_url.trim().trim_end_matches('/');
    let endpoint_matches_saved = saved_cred
        .as_ref()
        .is_some_and(|cred| match cred.base_url() {
            Some(saved) => saved.trim_end_matches('/') == endpoint_trimmed,
            None => provider_endpoint_matches_official(&norm, Some(endpoint_trimmed)),
        });

    let effective_protocol = protocol
        .or_else(|| {
            endpoint_matches_saved
                .then(|| saved_cred.as_ref().and_then(StoredCredential::protocol))
                .flatten()
        })
        .or_else(|| catalog_entry.as_ref().map(|e| e.protocol))
        .unwrap_or_else(|| infer_default_protocol(&norm));

    let resolved_key = api_key
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
        .or_else(|| {
            if !endpoint_matches_saved {
                return None;
            }
            saved_cred.as_ref().and_then(|cred| {
                cred.resolve_secret()
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
        })
        .or_else(|| {
            provider_endpoint_matches_official(&norm, Some(endpoint_trimmed))
                .then(|| env_var_for_provider(&norm))
                .and_then(|var| std::env::var(var).ok())
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        });

    Ok(ResolvedProbeRequest {
        provider_id: norm,
        base_url: effective_base_url,
        protocol: effective_protocol,
        api_key: resolved_key,
    })
}

fn spawn_approver_test(
    host: &NativeHost,
    target: ApproverTestTarget,
    event_tx: BridgeEventTx,
) -> JoinHandle<()> {
    let cfg = host.config().clone();
    let catalog = host
        .catalog()
        .cloned()
        .unwrap_or_else(ModelCatalog::builtin);
    tokio::spawn(async move {
        let outcome = match target {
            ApproverTestTarget::Saved(name) => dry_run_saved_verbose(&cfg, &catalog, name.trim())
                .await
                .map_err(|err| err.to_string()),
            ApproverTestTarget::CliDraft {
                name,
                command,
                args,
                pass_env,
                instructions_file,
            } => {
                let label = name.trim();
                let label = if label.is_empty() { "draft" } else { label };
                dry_run_test_cli_verbose(
                    &cfg,
                    label,
                    &command,
                    &args,
                    &pass_env,
                    instructions_file.as_deref(),
                )
                .await
                .map(|(resp, latency_ms)| {
                    format!(
                        "{label} (CLI · {}) · {:?} ({latency_ms}ms) {}",
                        command.display(),
                        resp.decision,
                        resp.reason
                    )
                })
                .map_err(|err| err.to_string())
            }
        };
        let _ = event_tx
            .send(BridgeEvent::ApproverTestFinished(outcome))
            .await;
    })
}

fn spawn_provider_probe(
    host: &NativeHost,
    provider_id: &str,
    base_url: Option<&str>,
    api_key: Option<String>,
    protocol: Option<WireProtocol>,
    event_tx: BridgeEventTx,
) -> JoinHandle<()> {
    let prepared = prepare_probe_request(host, provider_id, base_url, api_key, protocol);
    tokio::spawn(async move {
        let outcome = match prepared {
            Ok(req) => {
                let probe = probe_provider_connection(
                    req.protocol,
                    &req.provider_id,
                    &req.base_url,
                    req.api_key.as_deref(),
                )
                .await;
                if probe.ok {
                    Ok(probe.message)
                } else {
                    Err(probe.message)
                }
            }
            Err(err) => Err(err),
        };
        let _ = event_tx.send(BridgeEvent::ProbeFinished(outcome)).await;
    })
}

fn default_probe_base_url(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "anthropic" => Some("https://api.anthropic.com"),
        "openai" => Some("https://api.openai.com/v1"),
        "deepseek" => Some("https://api.deepseek.com"),
        "google" | "gemini" => Some(DEFAULT_GEMINI_BASE_URL),
        "ollama" => Some(DEFAULT_OLLAMA_BASE_URL),
        _ => None,
    }
}

fn infer_default_protocol(provider_id: &str) -> WireProtocol {
    match provider_id {
        "anthropic" => WireProtocol::AnthropicMessages,
        "openai" => WireProtocol::OpenAiResponses,
        "google" | "gemini" => WireProtocol::GoogleGemini,
        "ollama" => WireProtocol::OllamaNative,
        "azure" => WireProtocol::AzureOpenAi,
        "amazon-bedrock" | "bedrock" => WireProtocol::AwsBedrock,
        "google-vertex" | "vertex" => WireProtocol::GoogleVertex,
        _ => WireProtocol::OpenAiChat,
    }
}

fn report_to_changes_summary(report: &WorkspaceChangesReport) -> ChangesSummaryView {
    let rows = report
        .rows
        .iter()
        .enumerate()
        .map(|(idx, row)| ChangeRowView {
            index: idx + 1,
            path: row.change.edit.path.clone(),
            status: row.status.into(),
            first_turn: row.change.first,
            last_turn: row.change.last,
            edit_count: row.change.count,
            interrupted: row.change.interrupted,
            is_created: row.change.edit.before.is_none(),
        })
        .collect();
    ChangesSummaryView {
        rows,
        missing_snapshots: report.missing,
        has_pending_restore: report.pending.is_some(),
        restored_count: report.restored,
    }
}

fn extract_session_busy(err: &CliError) -> Option<SessionId> {
    match err {
        CliError::Store(StoreError::SessionBusy { session_id })
        | CliError::Core(CoreError::Store(StoreError::SessionBusy { session_id })) => {
            Some(*session_id)
        }
        _ => None,
    }
}

fn is_at_mention_media_path(display_path: &str) -> bool {
    Path::new(display_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf"
            )
        })
}

/// Expand `@path` mentions and encode staged [`AttachmentDraft`] items into [`ContentBlock`]s.
pub(crate) fn build_user_content_blocks(
    text: &str,
    attachments: &[AttachmentDraft],
    workspace_root: &Path,
) -> (Vec<ContentBlock>, Vec<String>) {
    let expanded = expand_at_mentions(text, workspace_root);
    let mut warnings = expanded.warnings;
    let mut media_blocks = expanded.media_blocks;
    let mut text_prompt = expanded.final_prompt;

    let canonical_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut seen_paths: HashSet<PathBuf> = expanded
        .attachments
        .iter()
        .map(|item| {
            let candidate = canonical_ws.join(&item.display_path);
            std::fs::canonicalize(&candidate).unwrap_or(candidate)
        })
        .collect();

    let had_expanded_context = !expanded.attachments.is_empty();
    let mut extra_appendix = String::new();
    // Image/PDF `@mentions` are charged to `total_media_bytes` (not `total_text_bytes`), so only
    // non-media attachments seed the text attachment budget.
    let mut total_text_bytes: usize = expanded
        .attachments
        .iter()
        .filter(|item| !is_at_mention_media_path(&item.display_path))
        .fold(0usize, |acc, item| acc.saturating_add(item.bytes));
    let mut total_media_bytes: usize = media_blocks.iter().fold(0usize, |acc, block| {
        let b64_len = match block {
            ContentBlock::Image {
                source: medal_protocol::MediaSource::Base64 { data },
                ..
            }
            | ContentBlock::Document {
                source: medal_protocol::MediaSource::Base64 { data },
                ..
            } => (data.len() / 4).saturating_mul(3),
            _ => 0,
        };
        acc.saturating_add(b64_len)
    });

    for draft in attachments {
        match draft {
            AttachmentDraft::ClipboardImage(img) => {
                append_clipboard_image(
                    img,
                    &mut media_blocks,
                    &mut warnings,
                    &mut total_media_bytes,
                );
            }
            AttachmentDraft::File {
                path,
                display_name,
                mime_type,
                ..
            } => {
                let resolved = if path.is_absolute() {
                    path.clone()
                } else {
                    canonical_ws.join(path)
                };
                let canonical = std::fs::canonicalize(&resolved).unwrap_or(resolved);
                if !seen_paths.insert(canonical.clone()) {
                    continue;
                }
                append_file_draft(
                    &canonical,
                    display_name,
                    mime_type.as_deref(),
                    &mut extra_appendix,
                    &mut media_blocks,
                    &mut warnings,
                    &mut total_text_bytes,
                    &mut total_media_bytes,
                );
            }
        }
    }

    if !extra_appendix.is_empty() {
        const CLOSE_TAG: &str = "</attached_workspace_context>";
        let trimmed = text_prompt.trim_end();
        if had_expanded_context && let Some(prefix) = trimmed.strip_suffix(CLOSE_TAG) {
            text_prompt = format!("{prefix}{extra_appendix}{CLOSE_TAG}");
        } else if trimmed.is_empty() {
            text_prompt = format!("<attached_workspace_context>\n{extra_appendix}{CLOSE_TAG}");
        } else {
            text_prompt =
                format!("{trimmed}\n\n<attached_workspace_context>\n{extra_appendix}{CLOSE_TAG}");
        }
    }

    let mut blocks = Vec::with_capacity(1 + media_blocks.len());
    if !text_prompt.trim().is_empty() {
        blocks.push(ContentBlock::text(text_prompt));
    }
    blocks.extend(media_blocks);
    (blocks, warnings)
}

fn append_clipboard_image(
    img: &ClipboardImageData,
    media_blocks: &mut Vec<ContentBlock>,
    warnings: &mut Vec<String>,
    total_media_bytes: &mut usize,
) {
    if img.bytes.is_empty() {
        warnings.push(format!(
            "skipped empty clipboard image '{}'",
            img.suggested_name
        ));
        return;
    }
    if img.bytes.len() > MAX_IMAGE_BYTES
        || total_media_bytes.saturating_add(img.bytes.len()) > MAX_ATTACHED_MEDIA_BYTES
    {
        warnings.push(format!(
            "skipped '{}': clipboard image exceeds attachment size limit",
            img.suggested_name
        ));
        return;
    }
    let mime = detect_image_mime(&img.bytes).map_or_else(
        || {
            if img.media_type.starts_with("image/") {
                Some(img.media_type.as_str())
            } else {
                None
            }
        },
        Some,
    );
    let Some(mime) = mime else {
        warnings.push(format!(
            "skipped '{}': unsupported clipboard image format '{}'",
            img.suggested_name, img.media_type
        ));
        return;
    };
    *total_media_bytes = total_media_bytes.saturating_add(img.bytes.len());
    media_blocks.push(ContentBlock::image_base64(mime, BASE64.encode(&img.bytes)));
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn append_file_draft(
    path: &Path,
    display_name: &str,
    mime_hint: Option<&str>,
    appendix: &mut String,
    media_blocks: &mut Vec<ContentBlock>,
    warnings: &mut Vec<String>,
    total_text_bytes: &mut usize,
    total_media_bytes: &mut usize,
) {
    let Ok(meta) = std::fs::metadata(path) else {
        warnings.push(format!("skipped unreadable attachment '{display_name}'"));
        return;
    };
    if meta.is_dir() {
        if *total_text_bytes >= MAX_ATTACHED_TOTAL_TEXT_BYTES {
            warnings.push(format!(
                "skipped directory '{display_name}': attachment text budget reached"
            ));
            return;
        }
        let walker = WalkBuilder::new(path)
            .max_depth(Some(4))
            .hidden(false)
            .filter_entry(|e| e.file_name() != ".git")
            .build();
        let mut entries = Vec::new();
        for item in walker.flatten() {
            let p = item.path();
            if p == path {
                continue;
            }
            if let Ok(rel) = p.strip_prefix(path) {
                let mut label = rel.display().to_string();
                if p.is_dir() {
                    label.push('/');
                }
                entries.push(label);
                if entries.len() >= MAX_ATTACHED_DIR_ENTRIES {
                    break;
                }
            }
        }
        entries.sort();
        let body = entries.join("\n");
        let remaining = MAX_ATTACHED_TOTAL_TEXT_BYTES.saturating_sub(*total_text_bytes);
        let (bounded, _) = medal_protocol::truncate_utf8_prefix(&body, remaining);
        *total_text_bytes = total_text_bytes.saturating_add(bounded.len());
        let _ = writeln!(appendix, "<directory path=\"{display_name}\">");
        appendix.push_str(bounded);
        if !bounded.ends_with('\n') && !bounded.is_empty() {
            appendix.push('\n');
        }
        appendix.push_str("</directory>\n");
        return;
    }

    if !meta.is_file() {
        warnings.push(format!("skipped non-regular attachment '{display_name}'"));
        return;
    }

    let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let is_image = mime_hint.is_some_and(|m| m.starts_with("image/"))
        || matches!(
            ext.as_deref(),
            Some("png" | "jpg" | "jpeg" | "gif" | "webp")
        );
    let is_pdf = mime_hint == Some("application/pdf") || matches!(ext.as_deref(), Some("pdf"));
    let is_ipynb = matches!(ext.as_deref(), Some("ipynb"));

    if is_image {
        if len > MAX_IMAGE_BYTES || total_media_bytes.saturating_add(len) > MAX_ATTACHED_MEDIA_BYTES
        {
            warnings.push(format!(
                "skipped '{display_name}': image exceeds attachment size limit"
            ));
            return;
        }
        let Ok(bytes) = std::fs::read(path) else {
            warnings.push(format!("failed to read image '{display_name}'"));
            return;
        };
        let Some(mime) = detect_image_mime(&bytes) else {
            warnings.push(format!(
                "skipped '{display_name}': invalid PNG/JPEG/GIF/WebP signature"
            ));
            return;
        };
        *total_media_bytes = total_media_bytes.saturating_add(bytes.len());
        media_blocks.push(ContentBlock::image_base64(mime, BASE64.encode(&bytes)));
        return;
    }

    if is_pdf {
        if len > MAX_PDF_INLINE_BYTES
            || total_media_bytes.saturating_add(len) > MAX_ATTACHED_MEDIA_BYTES
        {
            warnings.push(format!(
                "skipped '{display_name}': PDF exceeds attachment size limit"
            ));
            return;
        }
        let Ok(bytes) = std::fs::read(path) else {
            warnings.push(format!("failed to read PDF '{display_name}'"));
            return;
        };
        if !bytes.starts_with(b"%PDF-") {
            warnings.push(format!("skipped '{display_name}': invalid PDF header"));
            return;
        }
        let (_, extracted) = extract_pdf_summary(&bytes);
        *total_media_bytes = total_media_bytes.saturating_add(bytes.len());
        media_blocks.push(ContentBlock::document_base64(
            "application/pdf",
            BASE64.encode(&bytes),
            Some(display_name.to_owned()),
            (!extracted.is_empty()).then_some(extracted),
        ));
        return;
    }

    if is_ipynb {
        if len > MAX_IPYNB_BYTES {
            warnings.push(format!(
                "skipped '{display_name}': notebook exceeds size limit"
            ));
            return;
        }
        let Ok(raw) = std::fs::read_to_string(path) else {
            warnings.push(format!("failed to read notebook '{display_name}'"));
            return;
        };
        let Ok((rendered, images)) = parse_ipynb_notebook(&raw, display_name) else {
            warnings.push(format!("failed to parse notebook '{display_name}'"));
            return;
        };
        let remaining = MAX_ATTACHED_TOTAL_TEXT_BYTES.saturating_sub(*total_text_bytes);
        let cap = MAX_ATTACHED_TEXT_FILE_BYTES.min(remaining);
        let (bounded, _) = medal_protocol::truncate_utf8_prefix(&rendered, cap);
        *total_text_bytes = total_text_bytes.saturating_add(bounded.len());
        let _ = writeln!(appendix, "<notebook path=\"{display_name}\">");
        appendix.push_str(bounded);
        if !bounded.ends_with('\n') && !bounded.is_empty() {
            appendix.push('\n');
        }
        appendix.push_str("</notebook>\n");
        for (mime, b64, _) in images {
            let approx = (b64.len() / 4).saturating_mul(3);
            if total_media_bytes.saturating_add(approx) <= MAX_ATTACHED_MEDIA_BYTES {
                *total_media_bytes = total_media_bytes.saturating_add(approx);
                media_blocks.push(ContentBlock::image_base64(mime, b64));
            }
        }
        return;
    }

    if *total_text_bytes >= MAX_ATTACHED_TOTAL_TEXT_BYTES {
        warnings.push(format!(
            "skipped '{display_name}': attachment text budget reached"
        ));
        return;
    }
    let remaining = MAX_ATTACHED_TOTAL_TEXT_BYTES.saturating_sub(*total_text_bytes);
    let cap = MAX_ATTACHED_TEXT_FILE_BYTES.min(remaining);
    let Ok(file) = std::fs::File::open(path) else {
        warnings.push(format!("failed to open file '{display_name}'"));
        return;
    };
    let mut raw_bytes = Vec::new();
    let limit = u64::try_from(cap.saturating_add(1)).unwrap_or(u64::MAX);
    if file.take(limit).read_to_end(&mut raw_bytes).is_err() {
        warnings.push(format!("failed to read file '{display_name}'"));
        return;
    }
    if raw_bytes.contains(&0) {
        warnings.push(format!("skipped binary file '{display_name}'"));
        return;
    }
    let truncated = raw_bytes.len() > cap;
    if truncated {
        raw_bytes.truncate(cap);
    }
    let text_str = match std::str::from_utf8(&raw_bytes) {
        Ok(s) => s,
        Err(err) if truncated && err.valid_up_to() > 0 => {
            std::str::from_utf8(&raw_bytes[..err.valid_up_to()]).unwrap_or("")
        }
        Err(_) => {
            warnings.push(format!("skipped non-UTF-8 file '{display_name}'"));
            return;
        }
    };
    *total_text_bytes = total_text_bytes.saturating_add(text_str.len());
    let _ = writeln!(appendix, "<file path=\"{display_name}\">");
    appendix.push_str(text_str);
    if !text_str.ends_with('\n') && !text_str.is_empty() {
        appendix.push('\n');
    }
    if truncated {
        let _ = writeln!(
            appendix,
            "... [truncated: attached {} bytes]",
            text_str.len()
        );
    }
    appendix.push_str("</file>\n");
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use async_trait::async_trait;
    use futures::stream;
    use medal_bootstrap::config::resolve_config;
    use medal_core::{
        BoxStream, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
        SessionStore as _,
    };
    use medal_protocol::{
        ApprovalDecision, EntryPayload, PolicyMode, ReasoningEffort, StopReason, ThinkingConfig,
        TokenUsage, ToolCallId, UserQuestionResponse,
    };
    use medal_store::JsonlSessionStore;
    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tokio::sync::Mutex;

    use super::*;

    type StepSpec = Box<
        dyn FnOnce(ModelRequest) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
            + Send,
    >;

    struct OfflineProvider {
        steps: Mutex<VecDeque<StepSpec>>,
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl OfflineProvider {
        fn with_events(batches: Vec<Vec<Result<ModelStreamEvent, ProviderError>>>) -> Self {
            let steps = batches
                .into_iter()
                .map(|events| -> StepSpec { Box::new(move |_req| Box::pin(stream::iter(events))) })
                .collect();
            Self {
                steps: Mutex::new(steps),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn with_steps(steps: Vec<StepSpec>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        async fn requests(&self) -> Vec<ModelRequest> {
            self.requests.lock().await.clone()
        }
    }

    #[async_trait]
    impl ModelProvider for OfflineProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::claude_5_6()
        }

        async fn stream(
            &self,
            request: ModelRequest,
        ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
        {
            self.requests.lock().await.push(request.clone());
            let next = self.steps.lock().await.pop_front();
            match next {
                Some(factory) => Ok(factory(request)),
                None => Ok(Box::pin(stream::iter(vec![
                    Ok(ModelStreamEvent::TextDelta("ok".to_owned())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]))),
            }
        }
    }

    fn make_offline_launch(
        ws: &Path,
        session_dir: &Path,
        provider: Arc<dyn ModelProvider>,
    ) -> Launch {
        let options = LaunchOptions {
            no_sandbox: true,
            mode: Some(PolicyMode::Standard),
            model: Some("claude-sonnet-5-6".to_owned()),
            session_dir: Some(session_dir.to_path_buf()),
            no_skills: true,
            no_memory: true,
            ..LaunchOptions::new(ws)
        };
        let resolved = resolve_config(
            &options,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .expect("resolve offline config");
        let mut launch = Launch::new(resolved);
        launch.provider = Some(provider);
        launch.allow_unconfigured = true;
        launch.options.interactive = true;
        launch.options.auto_title = false;
        launch.options.catalog = Some(ModelCatalog::builtin());
        launch.options.auth_store = Some(AuthStore::default());
        launch
    }

    fn tool_call_step(
        id: &str,
        name: &str,
        args: &Value,
    ) -> Vec<Result<ModelStreamEvent, ProviderError>> {
        let call_id = ToolCallId::new(id).expect("valid tool call id");
        vec![
            Ok(ModelStreamEvent::ToolCallStart {
                id: call_id.clone(),
                name: name.to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: call_id.clone(),
                delta: args.to_string(),
            }),
            Ok(ModelStreamEvent::ToolCallEnd { id: call_id }),
            Ok(ModelStreamEvent::Usage(TokenUsage {
                input_tokens: 40,
                output_tokens: 12,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            })),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse,
            }),
        ]
    }

    async fn recv_event(handle: &SessionBridgeHandle) -> BridgeEvent {
        tokio::time::timeout(Duration::from_secs(10), handle.events().recv())
            .await
            .expect("timed out waiting for bridge event")
            .expect("bridge event channel closed unexpectedly")
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cold_open_coalesces_deltas_and_clean_shutdown_releases_lock() {
        let ws = tempdir().expect("ws");
        let session_dir = tempdir().expect("session_dir");
        std::fs::create_dir_all(ws.path().join(".git")).expect("create .git");
        std::fs::write(
            ws.path().join(".git/HEAD"),
            "ref: refs/heads/feat/desktop\n",
        )
        .expect("write HEAD");

        let mut rapid_events = vec![
            Ok(ModelStreamEvent::ThinkingDelta("plan ".to_owned())),
            Ok(ModelStreamEvent::ThinkingDelta("carefully".to_owned())),
        ];
        for i in 0..20 {
            rapid_events.push(Ok(ModelStreamEvent::TextDelta(format!("tok{i} "))));
        }
        rapid_events.push(Ok(ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 25,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })));
        rapid_events.push(Ok(ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn,
        }));

        let provider = Arc::new(OfflineProvider::with_events(vec![rapid_events]));
        let rt = TokioRuntime::new().expect("tokio runtime");
        let launch = make_offline_launch(ws.path(), session_dir.path(), provider);

        rt.handle().block_on(async {
            let bridge = spawn_session_bridge_with_launch(&rt, launch, None);

            // First event must be SessionOpened with git branch, pricing, and SessionCreated root.
            let session_id = match recv_event(&bridge).await {
                BridgeEvent::SessionOpened {
                    session_id,
                    git_branch,
                    model_id,
                    provider_id,
                    provider_ready,
                    pricing,
                    entries,
                    ..
                } => {
                    assert_eq!(git_branch.as_deref(), Some("feat/desktop"));
                    assert_eq!(model_id, "claude-sonnet-5-6");
                    assert_eq!(provider_id, "anthropic");
                    assert!(provider_ready);
                    assert!(pricing.is_some());
                    assert_eq!(entries.len(), 1);
                    assert!(matches!(
                        entries[0].payload,
                        EntryPayload::SessionCreated { .. }
                    ));
                    session_id
                }
                other => panic!("expected SessionOpened, got {other:?}"),
            };

            // Initial catalog and config snapshot follow SessionOpened.
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::CatalogUpdated { .. }
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::ConfigSnapshot(_)
            ));

            // Prompt triggers streaming deltas that coalesce into StreamBatch before TurnCompleted.
            bridge
                .send(UiCommand::Prompt {
                    text: "hello desktop".to_owned(),
                    attachments: Vec::new(),
                })
                .await
                .expect("send prompt");

            let mut batch_count = 0usize;
            let mut combined_text = String::new();
            let mut combined_thinking = String::new();
            let completed_reason = loop {
                match recv_event(&bridge).await {
                    BridgeEvent::StreamBatch {
                        text_delta,
                        thinking_delta,
                        ..
                    } => {
                        batch_count += 1;
                        combined_text.push_str(&text_delta);
                        combined_thinking.push_str(&thinking_delta);
                    }
                    BridgeEvent::Agent(AgentEvent::TurnCompleted { stop_reason, .. }) => {
                        break stop_reason;
                    }
                    BridgeEvent::Agent(_) => {}
                    other => panic!("unexpected event during turn: {other:?}"),
                }
            };

            assert_eq!(completed_reason, StopReason::EndTurn);
            assert_eq!(combined_thinking, "plan carefully");
            let mut expected_text = String::new();
            for i in 0..20 {
                let _ = write!(expected_text, "tok{i} ");
            }
            assert_eq!(combined_text, expected_text);
            assert!(
                (1..20).contains(&batch_count),
                "expected 22 deltas to coalesce into fewer batches, got {batch_count}"
            );

            // Session write lock is held while bridge is active.
            let store = JsonlSessionStore::new(session_dir.path());
            assert!(matches!(
                store.acquire_write_lock(&session_id).await,
                Err(StoreError::SessionBusy { .. })
            ));

            // Clean shutdown releases the write lock and emits BridgeClosed.
            bridge.shutdown_and_wait().await;
            let lock = store
                .acquire_write_lock(&session_id)
                .await
                .expect("write lock must be released after shutdown");
            drop(lock);
        });
    }

    #[test]
    fn cancels_in_flight_turn_cleanly() {
        let ws = tempdir().expect("ws");
        let session_dir = tempdir().expect("session_dir");

        let slow_step: StepSpec = Box::new(|_req| {
            Box::pin(stream::unfold(0u8, |stage| async move {
                match stage {
                    0 => Some((Ok(ModelStreamEvent::TextDelta("working...".to_owned())), 1)),
                    1 => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Some((
                            Ok(ModelStreamEvent::Done {
                                stop_reason: StopReason::EndTurn,
                            }),
                            2,
                        ))
                    }
                    _ => None,
                }
            }))
        });

        let provider = Arc::new(OfflineProvider::with_steps(vec![slow_step]));
        let rt = TokioRuntime::new().expect("tokio runtime");
        rt.handle().block_on(async {
            let bridge = spawn_session_bridge_with_launch(
                &rt,
                make_offline_launch(ws.path(), session_dir.path(), provider),
                None,
            );

            // Drain startup events (SessionOpened, CatalogUpdated, ConfigSnapshot).
            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;

            bridge
                .send(UiCommand::Prompt {
                    text: "take forever".to_owned(),
                    attachments: Vec::new(),
                })
                .await
                .expect("send prompt");

            // Wait for the first coalesced batch (~16ms) then cancel immediately.
            let mut saw_batch = false;
            while !saw_batch {
                match recv_event(&bridge).await {
                    BridgeEvent::StreamBatch { text_delta, .. } => {
                        assert_eq!(text_delta, "working...");
                        saw_batch = true;
                    }
                    BridgeEvent::Agent(AgentEvent::TurnStarted { .. }) => {}
                    other => panic!("unexpected event before cancel: {other:?}"),
                }
            }

            bridge.send(UiCommand::Cancel).await.expect("send cancel");

            let stop_reason = loop {
                match recv_event(&bridge).await {
                    BridgeEvent::Agent(AgentEvent::TurnCompleted { stop_reason, .. }) => {
                        break stop_reason;
                    }
                    BridgeEvent::Agent(_) | BridgeEvent::StreamBatch { .. } => {}
                    other => panic!("unexpected event while cancelling: {other:?}"),
                }
            };
            assert_eq!(stop_reason, StopReason::Cancelled);

            bridge.shutdown_and_wait().await;
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn handles_approve_tool_changes_diff_restore_and_ask_user() {
        let ws = tempdir().expect("ws");
        let session_dir = tempdir().expect("session_dir");

        let provider = Arc::new(OfflineProvider::with_events(vec![
            tool_call_step(
                "call_write",
                "write_file",
                &json!({ "path": "hello.txt", "content": "hello world\n" }),
            ),
            tool_call_step(
                "call_ask",
                "ask_user",
                &json!({
                    "question": "Pick a color",
                    "options": [{ "label": "Amber" }, { "label": "Slate" }]
                }),
            ),
            vec![
                Ok(ModelStreamEvent::TextDelta("All done.".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
        ]));

        let rt = TokioRuntime::new().expect("tokio runtime");
        rt.handle().block_on(async {
            let bridge = spawn_session_bridge_with_launch(
                &rt,
                make_offline_launch(ws.path(), session_dir.path(), provider),
                None,
            );

            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;

            bridge
                .send(UiCommand::Prompt {
                    text: "write file and ask question".to_owned(),
                    attachments: Vec::new(),
                })
                .await
                .expect("send prompt");

            let mut approved = false;
            let mut answered = false;
            loop {
                match recv_event(&bridge).await {
                    BridgeEvent::Agent(AgentEvent::ApprovalRequested {
                        call_id,
                        tool_name,
                        ..
                    }) => {
                        assert_eq!(tool_name, "write_file");
                        approved = true;
                        bridge
                            .send(UiCommand::ApproveTool {
                                call_id,
                                decision: ApprovalDecision::ApproveOnce,
                            })
                            .await
                            .expect("approve");
                    }
                    BridgeEvent::Agent(AgentEvent::UserQuestionRequested {
                        call_id,
                        request,
                        ..
                    }) => {
                        assert_eq!(request.question, "Pick a color");
                        answered = true;
                        bridge
                            .send(UiCommand::AnswerQuestion {
                                call_id,
                                response: UserQuestionResponse {
                                    selected_options: vec!["Amber".to_owned()],
                                    freeform_text: None,
                                    cancelled: false,
                                },
                            })
                            .await
                            .expect("answer question");
                    }
                    BridgeEvent::Agent(AgentEvent::TurnCompleted { stop_reason, .. }) => {
                        assert_eq!(stop_reason, StopReason::EndTurn);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(approved);
            assert!(answered);
            assert_eq!(
                std::fs::read_to_string(ws.path().join("hello.txt")).expect("read created file"),
                "hello world\n"
            );

            // RefreshChanges -> PreviewChangeDiff -> RestoreChange round-trip.
            bridge
                .send(UiCommand::RefreshChanges { from_turn: 1 })
                .await
                .expect("refresh changes");
            match recv_event(&bridge).await {
                BridgeEvent::ChangesUpdated { from_turn, summary } => {
                    assert_eq!(from_turn, 1);
                    assert_eq!(summary.rows.len(), 1);
                    assert_eq!(summary.rows[0].path, PathBuf::from("hello.txt"));
                    assert!(summary.rows[0].is_created);
                }
                other => panic!("expected ChangesUpdated, got {other:?}"),
            }

            bridge
                .send(UiCommand::PreviewChangeDiff {
                    from_turn: 1,
                    index: 1,
                })
                .await
                .expect("preview diff");
            match recv_event(&bridge).await {
                BridgeEvent::ChangeDiffResult {
                    path,
                    result: Ok(diff_text),
                    ..
                } => {
                    assert_eq!(path, "hello.txt");
                    assert!(diff_text.contains("hello world"));
                }
                other => panic!("expected ChangeDiffResult(Ok), got {other:?}"),
            }

            bridge
                .send(UiCommand::RestoreChange {
                    from_turn: 1,
                    index: Some(1),
                    expected_path: Some(PathBuf::from("hello.txt")),
                })
                .await
                .expect("restore change");
            let mut saw_restored_summary = false;
            while !saw_restored_summary {
                if let BridgeEvent::ChangesUpdated { summary, .. } = recv_event(&bridge).await {
                    assert_eq!(summary.restored_count, 1);
                    saw_restored_summary = true;
                }
            }
            assert!(!ws.path().join("hello.txt").exists());

            bridge.shutdown_and_wait().await;
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn switch_session_detects_session_busy_then_resumes_after_shutdown() {
        let ws = tempdir().expect("ws");
        let session_dir = tempdir().expect("session_dir");
        let rt = TokioRuntime::new().expect("tokio runtime");

        let provider_a = Arc::new(OfflineProvider::with_events(vec![vec![
            Ok(ModelStreamEvent::TextDelta("reply A".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ]]));
        let provider_b = Arc::new(OfflineProvider::with_events(vec![vec![
            Ok(ModelStreamEvent::TextDelta("reply B".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ]]));

        rt.handle().block_on(async {
            let bridge_a = spawn_session_bridge_with_launch(
                &rt,
                make_offline_launch(ws.path(), session_dir.path(), provider_a),
                None,
            );
            let bridge_b = spawn_session_bridge_with_launch(
                &rt,
                make_offline_launch(ws.path(), session_dir.path(), provider_b),
                None,
            );

            let sid_a = match recv_event(&bridge_a).await {
                BridgeEvent::SessionOpened { session_id, .. } => session_id,
                other => panic!("expected SessionOpened for A, got {other:?}"),
            };
            let _ = recv_event(&bridge_a).await;
            let _ = recv_event(&bridge_a).await;

            let sid_b = match recv_event(&bridge_b).await {
                BridgeEvent::SessionOpened { session_id, .. } => session_id,
                other => panic!("expected SessionOpened for B, got {other:?}"),
            };
            let _ = recv_event(&bridge_b).await;
            let _ = recv_event(&bridge_b).await;
            assert_ne!(sid_a, sid_b);

            // Complete one turn on each bridge so both sessions persist to JSONL and hold locks.
            for (bridge, prompt) in [(&bridge_a, "prompt A"), (&bridge_b, "prompt B")] {
                bridge
                    .send(UiCommand::Prompt {
                        text: prompt.to_owned(),
                        attachments: Vec::new(),
                    })
                    .await
                    .expect("send prompt");
                loop {
                    if matches!(
                        recv_event(bridge).await,
                        BridgeEvent::Agent(AgentEvent::TurnCompleted { .. })
                    ) {
                        break;
                    }
                }
            }

            // Switching bridge A to still-open session B must emit BridgeEvent::SessionBusy.
            bridge_a
                .send(UiCommand::SwitchSession {
                    target: Some(sid_b),
                })
                .await
                .expect("send busy switch");
            match recv_event(&bridge_a).await {
                BridgeEvent::SessionBusy { session_id, .. } => assert_eq!(session_id, sid_b),
                other => panic!("expected SessionBusy, got {other:?}"),
            }

            // Shutting down bridge B releases its lock; bridge A can now switch cleanly.
            bridge_b.shutdown_and_wait().await;

            bridge_a
                .send(UiCommand::SwitchSession {
                    target: Some(sid_b),
                })
                .await
                .expect("send unlocked switch");
            match recv_event(&bridge_a).await {
                BridgeEvent::SessionOpened {
                    session_id,
                    entries,
                    ..
                } => {
                    assert_eq!(session_id, sid_b);
                    assert!(
                        entries.len() >= 3,
                        "expected resumed branch entries, got {}",
                        entries.len()
                    );
                }
                other => panic!("expected SessionOpened for resumed B, got {other:?}"),
            }
            let _ = recv_event(&bridge_a).await; // CatalogUpdated
            let _ = recv_event(&bridge_a).await; // ConfigSnapshot

            // Switching to None starts a brand new session with only its SessionCreated root.
            bridge_a
                .send(UiCommand::SwitchSession { target: None })
                .await
                .expect("switch to new session");
            match recv_event(&bridge_a).await {
                BridgeEvent::SessionOpened {
                    session_id,
                    entries,
                    ..
                } => {
                    assert_ne!(session_id, sid_b);
                    assert_eq!(entries.len(), 1);
                    assert!(matches!(
                        entries[0].payload,
                        EntryPayload::SessionCreated { .. }
                    ));
                }
                other => panic!("expected SessionOpened for new session, got {other:?}"),
            }

            bridge_a.shutdown_and_wait().await;
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn expands_at_mentions_and_staged_attachments_plus_live_settings_and_probe() {
        let ws = tempdir().expect("ws");
        let session_dir = tempdir().expect("session_dir");
        std::fs::write(ws.path().join("notes.txt"), "important context\n").expect("write notes");
        std::fs::write(ws.path().join("extra.rs"), "fn demo() {}\n").expect("write extra");

        let provider = Arc::new(OfflineProvider::with_events(vec![vec![
            Ok(ModelStreamEvent::TextDelta("seen".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ]]));
        let rt = TokioRuntime::new().expect("tokio runtime");
        rt.handle().block_on(async {
            let bridge = spawn_session_bridge_with_launch(
                &rt,
                make_offline_launch(ws.path(), session_dir.path(), Arc::clone(&provider) as _),
                None,
            );
            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;

            // Minimal valid PNG bytes (1x1 header).
            let mut png = Vec::new();
            png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
            png.extend_from_slice(&13u32.to_be_bytes());
            png.extend_from_slice(b"IHDR");
            png.extend_from_slice(&1u32.to_be_bytes());
            png.extend_from_slice(&1u32.to_be_bytes());
            png.extend_from_slice(&[8, 6, 0, 0, 0]);

            bridge
                .send(UiCommand::Prompt {
                    text: "Inspect @notes.txt please".to_owned(),
                    attachments: vec![
                        AttachmentDraft::File {
                            path: ws.path().join("extra.rs"),
                            display_name: "extra.rs".to_owned(),
                            byte_len: Some(13),
                            mime_type: None,
                        },
                        AttachmentDraft::ClipboardImage(ClipboardImageData {
                            media_type: "image/png".to_owned(),
                            bytes: png,
                            suggested_name: "clipboard-1.png".to_owned(),
                        }),
                    ],
                })
                .await
                .expect("send multimodal prompt");

            loop {
                if matches!(
                    recv_event(&bridge).await,
                    BridgeEvent::Agent(AgentEvent::TurnCompleted { .. })
                ) {
                    break;
                }
            }

            let captured = provider.requests().await;
            assert_eq!(captured.len(), 1);
            let user_blocks = &captured[0].messages[0].content;
            let has_expanded_text = user_blocks.iter().any(|b| match b {
                ContentBlock::Text { text } => {
                    text.contains("important context") && text.contains("fn demo() {}")
                }
                _ => false,
            });
            let has_image = user_blocks.iter().any(|b| {
                matches!(b, ContentBlock::Image { media_type, .. } if media_type == "image/png")
            });
            assert!(has_expanded_text);
            assert!(has_image);

            // Live settings & queries: SetPolicyMode, SetThinking, RenameSession, RefreshStatus.
            bridge
                .send(UiCommand::SetPolicyMode {
                    mode: PolicyMode::Plan,
                })
                .await
                .expect("set policy mode");
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::Agent(AgentEvent::PolicyModeChanged {
                    current: PolicyMode::Plan,
                    ..
                })
            ));

            bridge
                .send(UiCommand::SetThinking {
                    thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
                })
                .await
                .expect("set thinking");
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::Agent(AgentEvent::ThinkingChanged { .. })
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::ConfigSnapshot(_)
            ));

            bridge
                .send(UiCommand::RenameSession {
                    title: "Desktop Test Session".to_owned(),
                })
                .await
                .expect("rename");
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::Agent(AgentEvent::SessionRenamed { ref title })
                    if title == "Desktop Test Session"
            ));

            bridge
                .send(UiCommand::RefreshStatus)
                .await
                .expect("refresh status");
            match recv_event(&bridge).await {
                BridgeEvent::StatusUpdated(status) => {
                    assert_eq!(status.policy_mode, PolicyMode::Plan);
                    assert_eq!(status.title.as_deref(), Some("Desktop Test Session"));
                }
                other => panic!("expected StatusUpdated, got {other:?}"),
            }

            bridge
                .send(UiCommand::RefreshRewindPoints)
                .await
                .expect("refresh rewind points");
            let point = match recv_event(&bridge).await {
                BridgeEvent::RewindPointsUpdated(points) => {
                    assert_eq!(points.len(), 1);
                    assert_eq!(points[0].turn_index, 1);
                    points[0].clone()
                }
                other => panic!("expected RewindPointsUpdated, got {other:?}"),
            };

            // Rewind conversation back before turn 1 and verify prefill_input is returned.
            bridge
                .send(UiCommand::Rewind {
                    point,
                    restore_files: false,
                })
                .await
                .expect("send rewind");
            let mut saw_rewind_completed = false;
            while !saw_rewind_completed {
                if let BridgeEvent::RewindCompleted {
                    prefill_input,
                    restored_files,
                } = recv_event(&bridge).await
                {
                    assert_eq!(restored_files, 0);
                    assert_eq!(prefill_input.as_deref(), Some("Inspect @notes.txt please"));
                    saw_rewind_completed = true;
                }
            }
            // Drain trailing RewindPointsUpdated / ChangesUpdated emitted by Rewind.
            let _ = recv_event(&bridge).await;
            let _ = recv_event(&bridge).await;

            // Offline ProbeProvider validation through probe_provider_connection (no network).
            bridge
                .send(UiCommand::ProbeProvider {
                    provider_id: "anthropic".to_owned(),
                    base_url: Some("https://api.anthropic.com".to_owned()),
                    api_key: None,
                    protocol: Some(WireProtocol::AnthropicMessages),
                })
                .await
                .expect("send keyless anthropic probe");
            match recv_event(&bridge).await {
                BridgeEvent::ProbeFinished(Err(msg)) => {
                    assert!(msg.contains("API key"), "{msg}");
                }
                other => panic!("expected ProbeFinished(Err), got {other:?}"),
            }

            bridge
                .send(UiCommand::ClearSessionApprovals)
                .await
                .expect("clear approvals");
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::Agent(AgentEvent::SessionApprovalsCleared { cleared_count: 0 })
            ));

            bridge.shutdown_and_wait().await;
        });
    }

    #[test]
    fn catalog_and_auth_helpers_redact_secrets_and_compute_readiness() {
        let ws = tempdir().expect("ws");
        let options = LaunchOptions {
            no_sandbox: true,
            no_skills: true,
            no_memory: true,
            ..LaunchOptions::new(ws.path())
        };
        let mut auth = AuthStore::new();
        auth.insert(
            "anthropic",
            StoredCredential::ApiKey {
                key: "sk-ant-api03-verysecretvalue9f2a".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        auth.insert(
            "customgw",
            StoredCredential::Keychain {
                service: "medal-cli".to_owned(),
                account: "customgw".to_owned(),
                base_url: Some("https://gw.example.invalid/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );

        let catalog = ModelCatalog::builtin();
        let cfg = resolve_config_with_auth(&options, None, None, &catalog, false, &auth, |_| None)
            .expect("resolve config");

        let summaries = collect_auth_summaries_from_store(&auth);
        assert_eq!(summaries.len(), 2);
        let ant = summaries
            .iter()
            .find(|s| s.provider_id == "anthropic")
            .expect("anthropic summary");
        assert!(!ant.is_keychain);
        assert!(!ant.masked_secret.contains("verysecretvalue"));
        assert!(ant.masked_secret.contains("9f2a"));

        let gw = summaries
            .iter()
            .find(|s| s.provider_id == "customgw")
            .expect("customgw summary");
        assert!(gw.is_keychain);
        assert_eq!(gw.masked_secret, "keychain:customgw");

        let choices = collect_catalog_models_with_env(&cfg, &catalog, &auth, &|_| None);
        assert_ne!(choices, Vec::new());
        let claude = choices
            .iter()
            .find(|c| c.provider_id == "anthropic" && c.model_id == "claude-sonnet-5-6")
            .expect("claude sonnet in catalog");
        assert!(claude.auth_ready);
        assert_eq!(claude.auth_tag.as_deref(), Some("auth.json"));

        let openai = choices
            .iter()
            .find(|c| c.provider_id == "openai" && c.model_id == "gpt-6.3-astra")
            .expect("gpt in catalog");
        assert!(!openai.auth_ready);
        assert_eq!(openai.auth_tag.as_deref(), Some("no key"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn handles_v2_config_git_and_bg_jobs() {
        use std::process::Command as StdCommand;

        let ws = tempdir().expect("ws");
        let session_dir = tempdir().expect("session_dir");
        let home = tempdir().expect("home");

        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(ws.path())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "dev@example.com"]);
        git(&["config", "user.name", "Dev"]);
        std::fs::write(ws.path().join("README.md"), "v1\n").expect("write readme");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(ws.path().join("README.md"), "v2\n").expect("modify readme");

        let provider = Arc::new(OfflineProvider::with_events(vec![]));
        let mut launch = make_offline_launch(ws.path(), session_dir.path(), provider);
        launch.config.medal_home = home.path().to_path_buf();
        launch.config.cache_path = home.path().join("cache/models.dev.json");

        let rt = TokioRuntime::new().expect("tokio runtime");
        rt.handle().block_on(async {
            let bridge = spawn_session_bridge_with_launch(&rt, launch, None);

            // Drain SessionOpened + CatalogUpdated + initial ConfigSnapshot.
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::SessionOpened { .. }
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::CatalogUpdated { .. }
            ));
            match recv_event(&bridge).await {
                BridgeEvent::ConfigSnapshot(snap) => {
                    assert_eq!(snap.approval.provider, "human");
                    assert!(snap.catalog_model_count > 0);
                }
                other => panic!("expected ConfigSnapshot, got {other:?}"),
            }

            // RefreshGitOverview + LoadGitFileDiff.
            bridge
                .send(UiCommand::RefreshGitOverview)
                .await
                .expect("send RefreshGitOverview");
            match recv_event(&bridge).await {
                BridgeEvent::GitOverviewUpdated(ov) => {
                    assert!(ov.is_git_repo);
                    assert_eq!(ov.commits.len(), 1);
                    assert!(ov.files.iter().any(|f| f.path == "README.md" && !f.staged));
                }
                other => panic!("expected GitOverviewUpdated, got {other:?}"),
            }

            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::GitBaseBranchDetected(_)
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::GitPrUpdated(_)
            ));
            bridge
                .send(UiCommand::SwitchGitBranch {
                    name: "feature/picker".into(),
                    create: true,
                })
                .await
                .unwrap();
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::GitBranchFinished(Ok(ov)) if ov.branch.as_deref() == Some("feature/picker")
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::GitBaseBranchDetected(_)
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::GitPrUpdated(_)
            ));
            bridge
                .send(UiCommand::LoadGitFileDiff {
                    path: "README.md".to_owned(),
                    staged: false,
                })
                .await
                .expect("send LoadGitFileDiff");
            match recv_event(&bridge).await {
                BridgeEvent::GitDiffResult {
                    title,
                    staged: Some(false),
                    result: Ok(diff_text),
                    ..
                } => {
                    assert_eq!(title, "README.md");
                    assert!(diff_text.contains("+v2"), "{diff_text}");
                }
                other => panic!("expected GitDiffResult(Ok), got {other:?}"),
            }

            // RefreshBgJobs returns empty list cleanly.
            bridge
                .send(UiCommand::RefreshBgJobs)
                .await
                .expect("send RefreshBgJobs");
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::BgJobsUpdated(jobs) if jobs.is_empty()
            ));

            // UpsertCustomModel persists and emits CatalogUpdated + ConfigSnapshot (no chat Notice).
            bridge
                .send(UiCommand::UpsertCustomModel {
                    id: "custom-v2".to_owned(),
                    previous_id: None,
                    config: Box::new(medal_bootstrap::config::CustomModelConfig {
                        provider: Some("mygw".to_owned()),
                        context_window: Some(64_000),
                        ..Default::default()
                    }),
                })
                .await
                .expect("send UpsertCustomModel");
            let mut saw_custom = false;
            for _ in 0..2 {
                match recv_event(&bridge).await {
                    BridgeEvent::ConfigSnapshot(snap) => {
                        saw_custom = snap.custom_models.contains_key("custom-v2");
                    }
                    BridgeEvent::Notice { text, .. } => {
                        panic!("UpsertCustomModel must not emit chat transcript Notice: {text}");
                    }
                    _ => {}
                }
            }
            assert!(saw_custom);

            bridge.shutdown_and_wait().await;
        });
    }

    #[test]
    fn into_shutdown_handle_completes_without_deadlock_when_event_rx_dropped() {
        let rt = TokioRuntime::new().expect("create tokio runtime");
        let ws = tempdir().expect("workspace tempdir");
        let sessions = tempdir().expect("session tempdir");

        let step: StepSpec = Box::new(|_req| {
            Box::pin(stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("hello".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]))
        });
        let provider = Arc::new(OfflineProvider::with_steps(vec![step]));
        let launch = make_offline_launch(ws.path(), sessions.path(), provider);
        let bridge = spawn_session_bridge_with_launch(&rt, launch, None);

        rt.handle().block_on(async move {
            let opened = recv_event(&bridge).await;
            let session_id = match opened {
                BridgeEvent::SessionOpened { session_id, .. } => session_id,
                other => panic!("expected SessionOpened, got {other:?}"),
            };

            // Convert directly into a shutdown handle (drops event_rx immediately without
            // draining remaining startup events) and verify shutdown finishes quickly and
            // releases the session write lock.
            let shutdown = bridge.into_shutdown_handle();
            tokio::time::timeout(Duration::from_secs(5), shutdown.shutdown_and_wait())
                .await
                .expect("into_shutdown_handle must not deadlock when event_rx is dropped");
            assert!(shutdown.is_closed());

            let store = JsonlSessionStore::new(sessions.path());
            let lock = store
                .acquire_write_lock(&session_id)
                .await
                .expect("session write lock released after shutdown");
            drop(lock);
        });
    }

    #[test]
    fn pending_stream_batch_coalesces_tool_call_deltas_and_progress_lines() {
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("call_write_1").expect("call_id");
        let mut batch = PendingStreamBatch::default();

        batch.push_tool_delta(
            turn_id,
            call_id.clone(),
            Some("write_file".to_owned()),
            "{\"path\":".to_owned(),
        );
        batch.push_tool_delta(turn_id, call_id.clone(), None, "\"src/lib.rs\"}".to_owned());
        for i in 1..=30 {
            batch.push_tool_progress(call_id.clone(), &format!("line {i}\n"));
        }

        let events = batch.take_events();
        assert_eq!(events.len(), 2);
        match &events[0] {
            BridgeEvent::ToolCallDeltaBatch { turn_id: t, deltas } => {
                assert_eq!(*t, turn_id);
                assert_eq!(deltas.len(), 1);
                assert_eq!(deltas[0].name.as_deref(), Some("write_file"));
                assert_eq!(deltas[0].args_delta, "{\"path\":\"src/lib.rs\"}");
            }
            other => panic!("expected ToolCallDeltaBatch, got {other:?}"),
        }
        match &events[1] {
            BridgeEvent::ToolProgressBatch { updates } => {
                assert_eq!(updates.len(), 1);
                let lines: Vec<&str> = updates[0].message.lines().collect();
                assert_eq!(lines.len(), MAX_COALESCED_PROGRESS_LINES);
                assert_eq!(lines.first().copied(), Some("line 11"));
                assert_eq!(lines.last().copied(), Some("line 30"));
            }
            other => panic!("expected ToolProgressBatch, got {other:?}"),
        }
    }

    #[test]
    fn switch_model_emits_catalog_config_snapshot_and_status_updated() {
        let ws = tempdir().expect("workspace tempdir");
        let sessions = tempdir().expect("sessions tempdir");
        let rt = TokioRuntime::new().expect("tokio runtime");

        let builtin = ModelCatalog::builtin();
        let target_model = builtin
            .list_entries(Some("anthropic"))
            .into_iter()
            .find(|entry| entry.model_id != "claude-sonnet-5-6")
            .map(|entry| entry.model_id.clone())
            .expect("second builtin anthropic model");

        let provider = Arc::new(OfflineProvider::with_steps(Vec::new()));
        let mut launch = make_offline_launch(ws.path(), sessions.path(), provider);
        let mut auth = AuthStore::new();
        auth.insert(
            "anthropic",
            StoredCredential::ApiKey {
                key: "sk-ant-offline-test-key".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        launch.options.auth_store = Some(auth);
        let bridge = spawn_session_bridge_with_launch(&rt, launch, None);

        rt.handle().block_on(async move {
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::SessionOpened { .. }
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::CatalogUpdated { .. }
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::ConfigSnapshot(_)
            ));

            bridge
                .send(UiCommand::SwitchModel {
                    model: target_model.clone(),
                })
                .await
                .expect("send switch model");

            let mut saw_model_changed = false;
            let mut saw_catalog = false;
            let mut saw_config = false;
            let mut saw_status = false;
            for _ in 0..8 {
                match recv_event(&bridge).await {
                    BridgeEvent::Agent(AgentEvent::ModelChanged { current, .. })
                        if current == target_model =>
                    {
                        saw_model_changed = true;
                    }
                    BridgeEvent::CatalogUpdated { .. } => saw_catalog = true,
                    BridgeEvent::ConfigSnapshot(_) => saw_config = true,
                    BridgeEvent::StatusUpdated(status) => {
                        assert_eq!(status.model, target_model);
                        saw_status = true;
                        break;
                    }
                    BridgeEvent::Notice {
                        text,
                        is_error: true,
                    }
                    | BridgeEvent::ConfigError(text) => {
                        panic!("unexpected switch_model error: {text}")
                    }
                    _ => {}
                }
            }
            assert!(saw_model_changed, "expected AgentEvent::ModelChanged");
            assert!(saw_catalog, "expected BridgeEvent::CatalogUpdated");
            assert!(saw_config, "expected BridgeEvent::ConfigSnapshot");
            assert!(saw_status, "expected BridgeEvent::StatusUpdated");

            bridge.shutdown_and_wait().await;
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn switch_model_and_thinking_persist_across_new_session_without_chat_notices() {
        let ws = tempdir().expect("workspace tempdir");
        let sessions = tempdir().expect("sessions tempdir");
        let rt = TokioRuntime::new().expect("tokio runtime");

        let builtin = ModelCatalog::builtin();
        let target_model = builtin
            .list_entries(Some("anthropic"))
            .into_iter()
            .find(|entry| entry.model_id != "claude-sonnet-5-6")
            .map(|entry| entry.model_id.clone())
            .expect("second builtin anthropic model");

        let provider = Arc::new(OfflineProvider::with_steps(Vec::new()));
        let mut launch = make_offline_launch(ws.path(), sessions.path(), provider);
        let mut auth = AuthStore::new();
        auth.insert(
            "anthropic",
            StoredCredential::ApiKey {
                key: "sk-ant-offline-test-key".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        launch.options.auth_store = Some(auth);
        let bridge = spawn_session_bridge_with_launch(&rt, launch, None);

        rt.handle().block_on(async move {
            let initial_sid = match recv_event(&bridge).await {
                BridgeEvent::SessionOpened { session_id, .. } => session_id,
                other => panic!("expected SessionOpened, got {other:?}"),
            };
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::CatalogUpdated { .. }
            ));
            assert!(matches!(
                recv_event(&bridge).await,
                BridgeEvent::ConfigSnapshot(_)
            ));

            bridge
                .send(UiCommand::SwitchModel {
                    model: target_model.clone(),
                })
                .await
                .expect("send switch model");

            let mut saw_status = false;
            for _ in 0..8 {
                match recv_event(&bridge).await {
                    BridgeEvent::Notice { text, .. } => {
                        panic!("SwitchModel must not emit chat transcript Notice: {text}");
                    }
                    BridgeEvent::ConfigError(err) => panic!("unexpected ConfigError: {err}"),
                    BridgeEvent::StatusUpdated(status) => {
                        assert_eq!(status.model, target_model);
                        saw_status = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(saw_status, "expected StatusUpdated after SwitchModel");

            bridge
                .send(UiCommand::SetThinking {
                    thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
                })
                .await
                .expect("send set thinking");

            let mut saw_thinking_cfg = false;
            for _ in 0..4 {
                match recv_event(&bridge).await {
                    BridgeEvent::Notice { text, .. } => {
                        panic!("SetThinking must not emit chat transcript Notice: {text}");
                    }
                    BridgeEvent::ConfigError(err) => panic!("unexpected ConfigError: {err}"),
                    BridgeEvent::ConfigSnapshot(_) => {
                        saw_thinking_cfg = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(
                saw_thinking_cfg,
                "expected ConfigSnapshot after SetThinking"
            );

            // Create a brand-new session: it must preserve the configured model & effort instead
            // of reverting back to the initial default.
            bridge
                .send(UiCommand::SwitchSession { target: None })
                .await
                .expect("send new session");

            let opened = recv_event(&bridge).await;
            match opened {
                BridgeEvent::SessionOpened {
                    session_id,
                    model_id,
                    thinking,
                    ..
                } => {
                    assert_ne!(session_id, initial_sid);
                    assert_eq!(model_id, target_model);
                    assert_eq!(thinking.effort, Some(ReasoningEffort::High));
                }
                other => panic!("expected SessionOpened for new session, got {other:?}"),
            }

            bridge.shutdown_and_wait().await;
        });
    }

    fn build_gateway_test_launch(
        ws: &Path,
        global_cfg: medal_bootstrap::config::FileConfig,
        auth: AuthStore,
    ) -> Launch {
        let catalog = ModelCatalog::builtin();
        let cli = LaunchOptions::new(ws);
        let resolved = resolve_config_with_auth(
            &cli,
            Some(global_cfg.clone()),
            None,
            &catalog,
            false,
            &auth,
            |_| None,
        )
        .expect("resolve gateway launch");
        let mut launch = Launch::new(resolved);
        launch.options.catalog = Some(catalog);
        launch.options.auth_store = Some(auth);
        launch.options.global_cfg = Some(global_cfg);
        launch
    }

    #[test]
    fn startup_gateway_hydration_discovers_advertised_context_window_and_respects_custom_override()
    {
        use medal_app::auth::StoredCredential;
        use medal_bootstrap::config::{CustomModelConfig, FileConfig};

        let rt = TokioRuntime::new().expect("tokio runtime");
        rt.handle().block_on(async {
            let ws = tempdir().expect("ws");
            let mut auth = AuthStore::default();
            auth.providers.insert(
                "my-gateway".to_owned(),
                StoredCredential::ApiKey {
                    key: "sk-gw".to_owned(),
                    base_url: Some("https://gateway.example.com/v1".to_owned()),
                    protocol: Some(WireProtocol::OpenAiChat),
                },
            );

            let mock_discover = |mut entry: CatalogModelEntry, api_key: Option<String>| async move {
                assert_eq!(api_key.as_deref(), Some("sk-gw"));
                assert_eq!(entry.provider_id, "my-gateway");
                assert_eq!(entry.model_id, "custom-1m-model");
                entry.capabilities.context_window = 1_000_000;
                entry.capabilities.max_output_tokens = 65_536;
                Ok(Some(entry))
            };

            // 1. Without explicit custom context_window, startup discovers 1M from `/v1/models`
            //    and preserves an explicit `effort = "off"` (`ThinkingMode::Disabled`) config.
            let mut global_cfg = FileConfig {
                provider: Some("my-gateway".to_owned()),
                model: Some("custom-1m-model".to_owned()),
                effort: Some("off".to_owned()),
                ..FileConfig::default()
            };
            let mut launch = build_gateway_test_launch(ws.path(), global_cfg.clone(), auth.clone());
            assert_eq!(launch.config.budget.context_window, 200_000);
            assert_eq!(launch.config.thinking.mode, ThinkingMode::Disabled);

            let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
            hydrate_desktop_gateway_model_with(&mut launch, &mut shutdown_rx, mock_discover).await;

            assert_eq!(launch.config.budget.context_window, 1_000_000);
            assert_eq!(
                launch.config.catalog_entry.capabilities.max_output_tokens,
                65_536
            );
            assert_eq!(launch.config.thinking.mode, ThinkingMode::Disabled);
            assert_eq!(
                launch
                    .options
                    .catalog
                    .as_ref()
                    .and_then(|c| c.lookup(Some("my-gateway"), "custom-1m-model"))
                    .map(|e| e.capabilities.context_window),
                Some(1_000_000)
            );

            // 2. Explicit `[models."custom-1m-model"].context_window` still wins over `/v1/models`.
            global_cfg.models.insert(
                "custom-1m-model".to_owned(),
                CustomModelConfig {
                    provider: Some("my-gateway".to_owned()),
                    context_window: Some(512_000),
                    ..CustomModelConfig::default()
                },
            );
            let mut launch_override = build_gateway_test_launch(ws.path(), global_cfg, auth);
            hydrate_desktop_gateway_model_with(
                &mut launch_override,
                &mut shutdown_rx,
                mock_discover,
            )
            .await;
            assert_eq!(launch_override.config.budget.context_window, 512_000);
            assert_eq!(
                launch_override
                    .config
                    .catalog_entry
                    .capabilities
                    .max_output_tokens,
                65_536
            );
        });
    }
}
