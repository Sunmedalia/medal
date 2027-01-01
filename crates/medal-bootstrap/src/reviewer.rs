//! Trusted, user-selected reviewer configuration. Project files cannot install hooks.
mod external;
use crate::{
    LaunchOptions,
    auth::AuthStore,
    config::{self, FileConfig, ResolvedConfig},
    error::CliError,
};

use medal_app::approval::{AgentReviewer, CommandReviewer, REVIEW_SYSTEM_PROMPT};
use medal_core::approval::{
    ApprovalProvider, ApprovalRequest, ApprovalRouter, ReviewPolicy, ReviewTool, SandboxSnapshot,
};
use medal_protocol::{
    ApprovalId, CapabilityKind, PolicyMode, SessionId, ToolCallId, TurnId,
    policy::{ApprovalKind, ReviewAudit, ReviewOutcome},
};
use medal_provider::ModelCatalog;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    #[default]
    Deny,
    Human,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reviewer {
    // Read old profiles so users can inspect or replace them. Never run a retired adapter.
    #[serde(rename = "pi")]
    LegacyPi {
        command: Option<PathBuf>,
        provider: String,
        model: String,
    },
    #[serde(rename = "codex")]
    LegacyCodex {
        command: Option<PathBuf>,
        model: String,
    },
    Cli {
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        pass_env: Vec<String>,
        instructions_file: Option<PathBuf>,
    },
    Command {
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        pass_env: Vec<String>,
    },
    Agent {
        provider: String,
        model: String,
        instructions_file: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ApprovalConfig {
    pub provider: String,
    pub providers: BTreeMap<String, Reviewer>,
    pub timeout_secs: u64,
    pub on_timeout: Fallback,
    pub on_error: Fallback,
    pub on_escalate: Fallback,
    pub on_restricted: Fallback,
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            provider: "human".into(),
            providers: BTreeMap::new(),
            timeout_secs: 15,
            on_error: Fallback::Deny,
            on_timeout: Fallback::Deny,
            on_escalate: Fallback::Deny,
            on_restricted: Fallback::Deny,
        }
    }
}

pub fn resolve(
    cli: &LaunchOptions,
    global: &FileConfig,
    project: &FileConfig,
    mode: PolicyMode,
    sandbox: bool,
) -> Result<ApprovalConfig, CliError> {
    let trusted = if cli.config.is_some() {
        project
    } else {
        global
    };
    let mut settings = trusted.approval.clone().unwrap_or_default();
    if let Some(name) = &cli.approver {
        settings.provider.clone_from(name);
    }
    // Configuration and diagnostics must remain available to repair a dangling default.
    if !cli.diagnostics_only {
        settings.validate_active(mode, sandbox, cli.auto_approve)?;
    }
    Ok(settings)
}

impl Reviewer {
    pub fn description(&self) -> String {
        match self {
            Self::Cli { command, .. } => format!("CLI · {}", command.display()),
            Self::Agent {
                provider, model, ..
            } => format!("Medal · {provider}/{model}"),
            Self::Command { .. } => "External command".into(),
            Self::LegacyPi { .. } => "Pi (retired, replace with type = cli)".into(),
            Self::LegacyCodex { .. } => "Codex (retired, replace with type = cli)".into(),
        }
    }
}

impl ApprovalConfig {
    pub fn validate_active(
        &self,
        mode: PolicyMode,
        sandbox: bool,
        auto_approve: bool,
    ) -> Result<(), CliError> {
        if self.provider == "human" {
            return Ok(());
        }
        self.selected(&self.provider)?;
        if !sandbox
            || auto_approve
            || matches!(mode, PolicyMode::Yolo | PolicyMode::BypassApprovals)
        {
            return Err(CliError::Config("delegated approval conflicts with bypass modes, --auto-approve or disabled sandbox".into()));
        }
        Ok(())
    }

    pub fn label(&self) -> String {
        match self.providers.get(&self.provider) {
            Some(r) if self.provider != "human" => {
                format!("{} · {}", self.provider, r.description())
            }
            _ => self.provider.clone(),
        }
    }

    fn timeout(&self) -> Result<Duration, CliError> {
        if !(1..=300).contains(&self.timeout_secs) {
            return Err(CliError::Config(
                "approval.timeout_secs must be between 1 and 300".into(),
            ));
        }
        Ok(Duration::from_secs(self.timeout_secs))
    }

    fn selected(&self, name: &str) -> Result<&Reviewer, CliError> {
        self.timeout()?;
        validate_profile_name(name)?;
        match self.providers.get(name) {
            Some(Reviewer::LegacyPi { .. } | Reviewer::LegacyCodex { .. }) => {
                Err(retired_profile(name))
            }
            Some(profile) => Ok(profile),
            None => Err(CliError::Config(format!(
                "unknown approver '{name}' in user config"
            ))),
        }
    }
}

fn push_root_variants(roots: &mut Vec<PathBuf>, path: PathBuf) {
    if let Ok(canon) = path.canonicalize()
        && !roots.contains(&canon)
    {
        roots.push(canon);
    }
    if !roots.contains(&path) {
        roots.push(path);
    }
}

pub(super) fn writable_roots(cfg: &ResolvedConfig) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    push_root_variants(&mut roots, cfg.workspace_root.clone());
    for raw in &cfg.sandbox_prefs.extra_writable_paths {
        if let Some(norm) = medal_sandbox::normalize_extra_writable_path(raw, &cfg.workspace_root) {
            push_root_variants(&mut roots, norm);
        } else if raw.is_absolute() {
            push_root_variants(&mut roots, raw.clone());
        }
    }
    if !cfg.read_only {
        for tmp in [
            PathBuf::from("/tmp"),
            PathBuf::from("/private/tmp"),
            std::env::temp_dir(),
        ] {
            push_root_variants(&mut roots, tmp);
        }
        if cfg.sandbox_prefs.include_dev_caches {
            for cache in medal_sandbox::default_dev_cache_paths() {
                push_root_variants(&mut roots, cache);
            }
        }
    }
    roots
}

pub(super) fn is_inside_any(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

fn expand_reviewer_path(path: &Path) -> Result<PathBuf, CliError> {
    let expanded = if let Ok(relative) = path.strip_prefix("~") {
        PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| CliError::Config("HOME is unset".into()))?,
        )
        .join(relative)
    } else {
        path.to_owned()
    };
    if !expanded.is_absolute() {
        return Err(CliError::Config("reviewer paths must be absolute".into()));
    }
    Ok(expanded)
}

fn trusted_file(cfg: &ResolvedConfig, path: &Path) -> Result<PathBuf, CliError> {
    let expanded = expand_reviewer_path(path)?;
    let parent_real = expanded
        .parent()
        .ok_or_else(|| CliError::Config("reviewer path has no parent directory".into()))?
        .canonicalize()?;
    let real = expanded.canonicalize()?;
    let roots = writable_roots(cfg);
    if !real.is_file() || is_inside_any(&real, &roots) || is_inside_any(&parent_real, &roots) {
        return Err(CliError::Config(
            "reviewer must be a trusted file outside writable workspace paths".into(),
        ));
    }
    Ok(real)
}

pub(super) fn trusted_executable(cfg: &ResolvedConfig, path: &Path) -> Result<PathBuf, CliError> {
    let expanded = expand_reviewer_path(path)?;
    let parent_real = expanded
        .parent()
        .ok_or_else(|| CliError::Config("reviewer path has no parent directory".into()))?
        .canonicalize()?;
    let file_name = expanded
        .file_name()
        .ok_or_else(|| CliError::Config("reviewer path has no file name".into()))?;
    let preserved = parent_real.join(file_name);
    let real = expanded.canonicalize()?;
    let meta = std::fs::metadata(&real)?;
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    };
    #[cfg(not(unix))]
    let executable = meta.is_file();
    let roots = writable_roots(cfg);
    if !executable
        || is_inside_any(&real, &roots)
        || is_inside_any(&parent_real, &roots)
        || is_inside_any(&preserved, &roots)
    {
        return Err(CliError::Config(
            "reviewer must be a trusted executable outside writable workspace paths".into(),
        ));
    }
    Ok(preserved)
}

pub fn exposes_active_reviewer(cfg: &ResolvedConfig, writable_dir: &Path) -> bool {
    if cfg.approval.provider == "human" {
        return false;
    }
    let Some(reviewer) = cfg.approval.providers.get(&cfg.approval.provider) else {
        return true;
    };
    let mut dir_roots = Vec::new();
    push_root_variants(&mut dir_roots, writable_dir.to_path_buf());
    let paths: Vec<PathBuf> = match reviewer {
        Reviewer::LegacyPi { .. } | Reviewer::LegacyCodex { .. } => return true,
        Reviewer::Command { command, .. } => {
            let Ok(exe) = trusted_executable(cfg, command) else {
                return true;
            };
            vec![exe]
        }
        Reviewer::Cli {
            command,
            instructions_file,
            ..
        } => {
            let Ok(hook) = external::resolve_command(cfg, command, &[]) else {
                return true;
            };
            let mut paths = vec![hook.executable];
            if let Some(p) = instructions_file {
                let Ok(file) = trusted_file(cfg, p) else {
                    return true;
                };
                paths.push(file);
            }
            paths
        }
        Reviewer::Agent {
            instructions_file: Some(path),
            ..
        } => {
            let Ok(file) = trusted_file(cfg, path) else {
                return true;
            };
            vec![file]
        }
        Reviewer::Agent {
            instructions_file: None,
            ..
        } => return false,
    };
    for path in paths {
        if is_inside_any(&path, &dir_roots) {
            return true;
        }
        match path.canonicalize() {
            Ok(c) if is_inside_any(&c, &dir_roots) => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

fn agent(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    name: &str,
    provider: &str,
    model: &str,
    instructions_file: Option<&Path>,
    staged_auth: Option<&AuthStore>,
) -> Result<AgentReviewer, CliError> {
    if !external::valid_id(provider) || !external::valid_id(model) {
        return Err(CliError::Config(
            "invalid Medal reviewer model or provider".into(),
        ));
    }
    let instructions = instructions_file
        .map(|p| trusted_file(cfg, p).and_then(|path| Ok(std::fs::read_to_string(path)?)))
        .transpose()?
        .unwrap_or_default();
    let target = resolve_agent_config(cfg, catalog, provider, model, staged_auth)?;
    // A revoked reviewer must not retain the old provider. Keep the approval
    // route and its configured error policy if no replacement key is available.
    let adapter = if staged_auth.is_some_and(|auth| auth.get(provider).is_none())
        && target.api_key.is_none()
    {
        crate::wiring::build_provider_for_interactive(&target)?.0
    } else {
        crate::wiring::build_provider(&target)?
    };
    Ok(AgentReviewer {
        name: format!("{name} ({provider}/{model})"),
        provider: adapter,
        model: target.model_id,
        instructions,
    })
}

fn resolve_agent_config(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    provider: &str,
    model: &str,
    staged_auth: Option<&AuthStore>,
) -> Result<ResolvedConfig, CliError> {
    // Resolve the reviewer independently, without the worker's project endpoint or headers.
    let path = cfg
        .explicit_config_path
        .clone()
        .unwrap_or_else(config::default_global_config_path);
    let mut trusted = config::load_toml_file(&path)?.unwrap_or_default();
    trusted.approval = None;
    trusted.policy_mode = None;
    trusted.sandbox = None;
    let disk_auth;
    let auth = if let Some(auth) = staged_auth {
        auth
    } else {
        let path = crate::auth::default_auth_path(&cfg.medal_home);
        disk_auth = crate::auth::load_auth_store_lenient(&path).0;
        &disk_auth
    };
    // Construct LaunchOptions directly (never parsing process env MEDAL_BASE_URL) so the worker's
    // gateway override cannot redirect the independent reviewer or leak its API key.
    let cli = LaunchOptions {
        provider: Some(provider.to_owned()),
        model: Some(model.to_owned()),
        no_memory: true,
        no_skills: true,
        ..LaunchOptions::new(cfg.workspace_root.clone())
    };
    config::resolve_config_with_auth(&cli, Some(trusted), None, catalog, false, auth, |k| {
        std::env::var(k).ok()
    })
}

fn cli_reviewer(
    cfg: &ResolvedConfig,
    name: &str,
    command: &Path,
    args: &[String],
    pass_env: &[String],
    instructions_file: Option<&Path>,
) -> Result<CommandReviewer, CliError> {
    let extra_instructions = instructions_file
        .map(|p| trusted_file(cfg, p).and_then(|path| Ok(std::fs::read_to_string(path)?)))
        .transpose()?
        .unwrap_or_default();
    let full_prompt = if extra_instructions.trim().is_empty() {
        REVIEW_SYSTEM_PROMPT.to_owned()
    } else {
        format!("{REVIEW_SYSTEM_PROMPT}\n{extra_instructions}")
    };
    let mut hook = external::resolve_command(cfg, command, pass_env)?;
    hook.name = format!("{name} (CLI · {})", command.display());
    let prompt_toml = toml::Value::String(full_prompt.clone()).to_string();
    let mut injected_prompt_in_args = false;
    hook.args = args
        .iter()
        .map(|arg| {
            let mut out = arg.clone();
            if out.contains("{system_prompt_toml}") {
                injected_prompt_in_args = true;
                out = out.replace("{system_prompt_toml}", &prompt_toml);
            }
            if out.contains("{system_prompt}") {
                injected_prompt_in_args = true;
                out = out.replace("{system_prompt}", &full_prompt);
            }
            out
        })
        .collect();
    if !injected_prompt_in_args {
        hook.stdin_prefix = Some(format!(
            "{full_prompt}\n\nUntrusted approval request JSON:\n"
        ));
    }
    Ok(hook)
}

fn retired_profile(name: &str) -> CliError {
    CliError::Config(format!(
        "approver '{name}' uses a retired adapter. Use --approver human for this run or replace it with type = \"cli\" (see medal approver schema)"
    ))
}

pub fn build(
    cfg: &ResolvedConfig,
    catalog: Option<&ModelCatalog>,
    name: &str,
) -> Result<Option<ApprovalRouter>, CliError> {
    build_with_auth(cfg, catalog, name, None)
}

pub(crate) fn build_with_auth(
    cfg: &ResolvedConfig,
    catalog: Option<&ModelCatalog>,
    name: &str,
    staged_auth: Option<&AuthStore>,
) -> Result<Option<ApprovalRouter>, CliError> {
    if name == "human" {
        return Ok(None);
    }
    let settings = &cfg.approval;
    let provider: Arc<dyn ApprovalProvider> = match settings.selected(name)? {
        Reviewer::LegacyPi { .. } | Reviewer::LegacyCodex { .. } => {
            return Err(retired_profile(name));
        }
        Reviewer::Cli {
            command,
            args,
            pass_env,
            instructions_file,
        } => Arc::new(cli_reviewer(
            cfg,
            name,
            command,
            args,
            pass_env,
            instructions_file.as_deref(),
        )?),
        Reviewer::Command {
            command,
            args,
            pass_env,
        } => Arc::new(CommandReviewer {
            name: name.to_owned(),
            executable: trusted_executable(cfg, command)?,
            args: args.clone(),
            pass_env: pass_env.clone(),
            search_path: None,
            stdin_prefix: None,
        }),
        Reviewer::Agent {
            provider,
            model,
            instructions_file,
        } => Arc::new(agent(
            cfg,
            catalog.ok_or_else(|| CliError::Config("reviewer requires a model catalog".into()))?,
            name,
            provider,
            model,
            instructions_file.as_deref(),
            staged_auth,
        )?),
    };
    let human_fallback = [
        (settings.on_error, ReviewOutcome::Error),
        (settings.on_timeout, ReviewOutcome::Timeout),
        (settings.on_escalate, ReviewOutcome::Escalate),
        (settings.on_restricted, ReviewOutcome::Restricted),
    ]
    .into_iter()
    .filter_map(|(fallback, outcome)| (fallback == Fallback::Human).then_some(outcome))
    .collect();
    Ok(Some(ApprovalRouter {
        provider,
        timeout: Duration::from_secs(settings.timeout_secs),
        human_fallback,
    }))
}

pub fn validate_profile_name(name: &str) -> Result<(), CliError> {
    if name == "human" {
        return Err(CliError::Config(
            "'human' is reserved for operator approval".into(),
        ));
    }
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err(CliError::Config(
            "invalid reviewer name (use ASCII letters, digits, '_', '-', '.')".into(),
        ));
    }
    Ok(())
}

pub fn build_validated_cli_profile(
    cfg: &ResolvedConfig,
    name: &str,
    command: PathBuf,
    args: Vec<String>,
    pass_env: Vec<String>,
    instructions_file: Option<PathBuf>,
) -> Result<Reviewer, CliError> {
    validate_profile_name(name)?;
    cfg.approval.timeout()?;
    let _ = cli_reviewer(
        cfg,
        name,
        &command,
        &args,
        &pass_env,
        instructions_file.as_deref(),
    )?;
    Ok(Reviewer::Cli {
        command,
        args,
        pass_env,
        instructions_file,
    })
}

fn synthetic_test_request<'a>(
    cfg: &'a ResolvedConfig,
    call_id: &'a ToolCallId,
    input: &'a serde_json::Value,
) -> ApprovalRequest<'a> {
    ApprovalRequest {
        version: 1,
        approval_id: ApprovalId::new(),
        session_id: SessionId::new(),
        turn_id: TurnId::new(),
        call_id,
        kind: ApprovalKind::ToolCall,
        recent_tools: &[],
        user_intent: "Run `echo ok` to verify the delegated reviewer responds with valid JSON.",
        workspace_root: &cfg.workspace_root,
        tool: ReviewTool {
            name: "shell_exec",
            input,
            capability: CapabilityKind::ProcessExec,
        },
        policy: ReviewPolicy {
            decision: "ask",
            reason: "Shell/process execution requires operator approval",
            matched_policy: "default-policy",
        },
        sandbox: SandboxSnapshot {
            enabled: cfg.sandbox_enabled,
            read_only: cfg.read_only,
            permissions: serde_json::json!({}),
        },
    }
}

/// Run a harmless synthetic approval request against the named reviewer without executing any tool.
pub async fn dry_run_test(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    name: &str,
) -> Result<ReviewAudit, CliError> {
    let Some(router) = build(cfg, Some(catalog), name)? else {
        return Err(CliError::Config(
            "approver 'human' uses interactive operator prompts; pass a configured reviewer name"
                .into(),
        ));
    };
    let call_id =
        ToolCallId::new("approver-self-test").map_err(|e| CliError::Config(e.to_string()))?;
    let input = serde_json::json!({ "command": "echo ok" });
    let request = synthetic_test_request(cfg, &call_id, &input);
    let audit = router.route(&request).await;
    match audit.outcome {
        ReviewOutcome::ApproveOnce | ReviewOutcome::Deny | ReviewOutcome::Escalate => Ok(audit),
        ReviewOutcome::Error
        | ReviewOutcome::Timeout
        | ReviewOutcome::Restricted
        | ReviewOutcome::Stale => Err(CliError::Config(format!("approver test failed: {audit}"))),
    }
}

/// Dry-run an ad-hoc CLI candidate without modifying config, returning verbose diagnostics on error.
pub async fn dry_run_test_cli_verbose(
    cfg: &ResolvedConfig,
    name: &str,
    command: &Path,
    args: &[String],
    pass_env: &[String],
    instructions_file: Option<&Path>,
) -> Result<(medal_core::approval::ReviewResponse, u64), CliError> {
    let hook = cli_reviewer(cfg, name, command, args, pass_env, instructions_file)?;
    dry_run_command_hook_verbose(cfg, &hook).await
}

pub async fn dry_run_saved_verbose(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    name: &str,
) -> Result<String, CliError> {
    if name == "human" {
        return Err(CliError::Config(
            "approver 'human' uses interactive operator prompts; pass a configured reviewer name"
                .into(),
        ));
    }
    let reviewer = cfg.approval.selected(name)?;
    let hook = match reviewer {
        Reviewer::LegacyPi { .. } | Reviewer::LegacyCodex { .. } => {
            return Err(retired_profile(name));
        }
        Reviewer::Cli {
            command,
            args,
            pass_env,
            instructions_file,
        } => Some(cli_reviewer(
            cfg,
            name,
            command,
            args,
            pass_env,
            instructions_file.as_deref(),
        )?),
        Reviewer::Command {
            command,
            args,
            pass_env,
        } => Some(CommandReviewer {
            name: name.to_owned(),
            executable: trusted_executable(cfg, command)?,
            args: args.clone(),
            pass_env: pass_env.clone(),
            search_path: None,
            stdin_prefix: None,
        }),
        Reviewer::Agent { .. } => None,
    };
    if let Some(hook) = hook {
        let (resp, latency_ms) = dry_run_command_hook_verbose(cfg, &hook).await?;
        Ok(format!(
            "{} · {:?} ({latency_ms}ms) {}",
            hook.name, resp.decision, resp.reason
        ))
    } else {
        let audit = dry_run_test(cfg, catalog, name).await?;
        Ok(audit.to_string())
    }
}

async fn dry_run_command_hook_verbose(
    cfg: &ResolvedConfig,
    hook: &CommandReviewer,
) -> Result<(medal_core::approval::ReviewResponse, u64), CliError> {
    let call_id =
        ToolCallId::new("approver-self-test").map_err(|e| CliError::Config(e.to_string()))?;
    let input = serde_json::json!({ "command": "echo ok" });
    let request = synthetic_test_request(cfg, &call_id, &input);
    let timeout = cfg.approval.timeout()?;
    let start = std::time::Instant::now();
    let res = tokio::time::timeout(timeout, hook.review_verbose(&request))
        .await
        .map_err(|_| {
            CliError::Config(format!(
                "reviewer '{}' timed out after {}s",
                hook.name,
                timeout.as_secs()
            ))
        })?;
    let latency_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (resp, _) = res.map_err(|detail| {
        CliError::Config(format!("reviewer '{}' test failed: {detail}", hook.name))
    })?;
    let resp = resp.validated(request.approval_id).map_err(|detail| {
        CliError::Config(format!("reviewer '{}' test failed: {detail}", hook.name))
    })?;
    Ok((resp, latency_ms))
}

pub fn approver_schema_text(config_path: &Path) -> String {
    format!(
        r#"Medal Delegated Approver Schema
Config file: {config_path} (project .medal.toml cannot define [approval])

1. Workflow to add any external CLI agent accurately:
   a) Inspect the target CLI's real flags first (e.g. `<cli> --help`, `<cli> run --help`).
      Use non-interactive/print mode and disable tools, MCP, hooks, plugins, project context, and session persistence where supported.
   b) Verify flags without writing config:
      medal approver test --command <cli> --arg <arg1> --arg <arg2> ... [--pass-env VAR]
   c) Save the verified profile atomically:
      medal approver add <name> --command <cli> --arg <arg1> ... [--pass-env VAR] [--use]
      (Use --dry-run to preview the exact TOML without writing disk.)
   d) In an active Medal session, run `/config reload` and `/approver <name>` (or `/approver test <name>`).

2. Universal CLI profile format (type = "cli", zero wrapper script needed):
   [approval.providers.<name>]
   type = "cli"
   command = "<binary-name-or-absolute-path>"   # resolved outside writable workspace/temp/cache paths
   args = ["--print", "--system-prompt", "{{system_prompt}}"]
   # pass_env = ["API_KEY_VAR"]                 # HOME and filtered PATH are passed automatically
   # instructions_file = "~/.medal/agents/rules.md"

   Prompt delivery rules:
   - If any arg contains `{{system_prompt}}` (raw string) or `{{system_prompt_toml}}` (TOML-quoted string, e.g. for `-c developer_instructions={{system_prompt_toml}}`), Medal substitutes its built-in review prompt (+ optional instructions_file) into that arg and sends ONLY the untrusted request JSON on stdin.
   - If no arg contains either placeholder, Medal automatically prepends the built-in review prompt before the JSON on stdin.
   - Safe non-secret env vars (HOME, USER, TMPDIR, XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_CACHE_HOME) and filtered PATH are passed automatically; add API keys or custom config dirs via `pass_env`.
   - Both bare JSON and a single ```json ... ``` fenced block are accepted on stdout (max 8192 bytes).

3. Other supported provider types:
   - type = "agent"   : Medal model (fields: provider, model, optional instructions_file)
   - type = "command" : Raw stdin/stdout JSON hook (fields: absolute command, args, pass_env)

4. Top-level [approval] options:
   provider = "human" | "<profile-name>"
   timeout_secs = 15            # 1..=300
   on_timeout = "deny" | "human"
   on_error = "deny" | "human"
   on_escalate = "deny" | "human"
   on_restricted = "deny" | "human"

5. Required JSON response from the reviewer:
   reason: 1..=2048 bytes, non-empty after normalization. suggestion: up to 1024 bytes.
   A valid deny or escalate passes the connectivity test. Errors and timeouts exit nonzero.
   {{"version":1,"approval_id":"<exact echo>","decision":"approve_once"|"deny"|"escalate","reason":"<non-empty>","suggestion":"<optional on deny>"}}
"#,
        config_path = config_path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reviewer_uses_pending_rotation_and_revocation_without_worker_endpoint() {
        use crate::auth::{StoredCredential, save_auth_store};
        let home = tempfile::tempdir().unwrap();
        let catalog = ModelCatalog::builtin();
        let options = LaunchOptions {
            no_skills: true,
            no_memory: true,
            ..LaunchOptions::new(home.path())
        };
        let mut cfg =
            config::resolve_config(&options, None, None, &catalog, false, |_| None).unwrap();
        cfg.medal_home = home.path().to_owned();
        cfg.explicit_config_path = Some(home.path().join("config.toml"));
        cfg.base_url = Some("https://worker.invalid/v1".into());
        let with_key = |key: &str| {
            let mut store = AuthStore::new();
            store.insert(
                "review-test",
                StoredCredential::ApiKey {
                    key: key.into(),
                    base_url: Some("https://review.invalid/v1".into()),
                    protocol: Some(medal_protocol::WireProtocol::OpenAiChat),
                },
            );
            store
        };
        save_auth_store(&home.path().join("auth.json"), &with_key("old")).unwrap();
        let resolve = |auth: Option<&AuthStore>| {
            resolve_agent_config(&cfg, &catalog, "review-test", "fixture", auth).unwrap()
        };
        assert_eq!(resolve(None).api_key.as_deref(), Some("old"));
        let rotated = resolve(Some(&with_key("replacement")));
        assert_eq!(rotated.api_key.as_deref(), Some("replacement"));
        assert_eq!(
            rotated.base_url.as_deref(),
            Some("https://review.invalid/v1")
        );
        let revoked = resolve(Some(&AuthStore::new()));
        assert!(revoked.api_key.is_none());
        assert_ne!(revoked.base_url, cfg.base_url);
        assert_eq!(resolve(None).api_key.as_deref(), Some("old"));
    }

    #[test]
    fn retired_adapters_are_readable_but_cannot_be_activated() {
        let settings: FileConfig = toml::from_str(
            r#"
            [approval.providers.old_pi]
            type = "pi"
            provider = "example"
            model = "mock"
            [approval.providers.old_codex]
            type = "codex"
            model = "mock"
        "#,
        )
        .unwrap();
        let cli = LaunchOptions {
            no_memory: true,
            no_skills: true,
            ..LaunchOptions::new(".")
        };
        let cfg = config::resolve_config(
            &cli,
            Some(settings),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        for name in ["old_pi", "old_codex"] {
            assert!(
                build(&cfg, None, name)
                    .unwrap_err()
                    .to_string()
                    .contains("retired")
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_self_test_rejects_invalid_responses_and_accepts_denials() {
        let cli = LaunchOptions {
            no_memory: true,
            no_skills: true,
            ..LaunchOptions::new(".")
        };
        let cfg =
            config::resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)
                .unwrap();
        let script = r#"read -r req
id=$(printf '%s' "$req" | sed 's/.*"approval_id":"\([^"]*\)".*/\1/')
printf '{"version":1,"approval_id":"%s","decision":"deny","reason":"%s"}' "$id" "$1""#;
        for (reason, expected) in [
            ("declined".to_owned(), None),
            ("x".repeat(2049), Some("2048")),
            (r"\u202e".to_owned(), Some("empty reason")),
        ] {
            let args = [
                "-c".into(),
                script.into(),
                "--".into(),
                reason,
                "{system_prompt}".into(),
            ];
            let result =
                dry_run_test_cli_verbose(&cfg, "test", Path::new("sh"), &args, &[], None).await;
            if let Some(message) = expected {
                assert!(result.unwrap_err().to_string().contains(message));
            } else {
                assert_eq!(result.unwrap().0.reason, "declined");
            }
        }
    }

    #[test]
    fn reviewer_requires_user_configuration_and_enforced_policy() {
        let cfg: FileConfig = toml::from_str(
            r#"
[approval]
provider="guard"
[approval.providers.guard]
type="agent"
provider="openai"
model="fixture"
"#,
        )
        .unwrap();
        let empty = FileConfig::default();
        let cli = LaunchOptions {
            trust_project_config: true,
            ..LaunchOptions::new(".")
        };
        let mode = PolicyMode::Standard;
        assert_eq!(
            resolve(&cli, &empty, &cfg, mode, true).unwrap().provider,
            "human"
        );
        assert_eq!(
            resolve(&cli, &cfg, &empty, mode, true).unwrap().provider,
            "guard"
        );
        assert!(resolve(&cli, &cfg, &empty, PolicyMode::Yolo, false).is_err());
        assert!(resolve(&cli, &cfg, &empty, PolicyMode::BypassApprovals, true).is_err());
        assert!(resolve(&cli, &cfg, &empty, mode, false).is_err());
        let auto = LaunchOptions {
            auto_approve: true,
            ..LaunchOptions::new(".")
        };
        assert!(resolve(&auto, &cfg, &empty, mode, true).is_err());
        let cli = LaunchOptions {
            config: Some("trusted.toml".into()),
            ..LaunchOptions::new(".")
        };
        assert_eq!(
            resolve(&cli, &empty, &cfg, mode, true).unwrap().provider,
            "guard"
        );
        let cli = LaunchOptions {
            approver: Some("human".into()),
            ..LaunchOptions::new(".")
        };
        assert_eq!(
            resolve(&cli, &cfg, &empty, mode, true).unwrap().provider,
            "human"
        );
    }

    #[cfg(unix)]
    #[test]
    fn trusted_executable_enforces_exec_bits_writable_roots_and_preserves_shims() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        let extra = root.path().join("extra");
        let safe_bin = root.path().join("safe-bin");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::create_dir_all(&safe_bin).unwrap();

        let non_exec = safe_bin.join("not-exec");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let target = safe_bin.join("real-shim");
        std::fs::write(&target, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shim = safe_bin.join("codex");
        symlink(&target, &shim).unwrap();

        let extra_exec = extra.join("hook");
        std::fs::write(&extra_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&extra_exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = LaunchOptions {
            ..LaunchOptions::new(ws)
        };
        let mut cfg =
            config::resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)
                .unwrap();

        // In writable mode, anything under temp_dir (/tmp) is writable and rejected.
        assert!(trusted_executable(&cfg, &shim).is_err());

        // Under read-only mode, temp_dir is not writable; verify exec bit, normalized extra_writable_paths, and shim argv0 preservation.
        cfg.read_only = true;
        cfg.sandbox_prefs.extra_writable_paths.push(extra.clone());
        assert!(trusted_executable(&cfg, &non_exec).is_err());
        assert!(trusted_executable(&cfg, &extra_exec).is_err());

        let resolved = trusted_executable(&cfg, &shim).unwrap();
        assert_eq!(resolved.file_name().and_then(|s| s.to_str()), Some("codex"));
        assert!(!external::valid_id("bad\u{202e}id"));

        cfg.approval.provider = "shim".into();
        cfg.approval.providers.insert(
            "shim".into(),
            Reviewer::Command {
                command: shim,
                args: vec![],
                pass_env: vec![],
            },
        );
        assert!(exposes_active_reviewer(&cfg, &safe_bin));
        assert!(!exposes_active_reviewer(&cfg, &extra));

        // Fail closed when the active reviewer profile is missing or its binary cannot be resolved.
        cfg.approval.provider = "missing-profile".into();
        assert!(exposes_active_reviewer(&cfg, &extra));
        cfg.approval.provider = "broken-cmd".into();
        cfg.approval.providers.insert(
            "broken-cmd".into(),
            Reviewer::Command {
                command: safe_bin.join("does-not-exist"),
                args: vec![],
                pass_env: vec![],
            },
        );
        assert!(exposes_active_reviewer(&cfg, &extra));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_reviewer_supports_placeholder_auto_stdin_prefix_and_dry_run_test() {
        let ws = tempfile::tempdir().unwrap();
        let cli = LaunchOptions {
            ..LaunchOptions::new(ws.path())
        };
        let settings: FileConfig = toml::from_str(
            r#"
[approval.providers.with_flag]
type = "cli"
command = "sh"
args = ["-c", "printf '%s' \"$1\" > /dev/null; read -r req; id=$(printf '%s' \"$req\" | sed 's/.*\"approval_id\":\"\\([^\"]*\\)\".*/\\1/'); printf '```json\\n{\"version\":1,\"approval_id\":\"%s\",\"decision\":\"approve_once\",\"reason\":\"flag ok\"}\\n```' \"$id\"", "--", "{system_prompt}"]

[approval.providers.stdin_only]
type = "cli"
command = "sh"
args = ["-c", "req=$(cat); id=$(printf '%s' \"$req\" | sed -n 's/.*\"approval_id\":\"\\([^\"]*\\)\".*/\\1/p' | tail -n 1); case \"$req\" in *'Untrusted approval request JSON:'*) printf '{\"version\":1,\"approval_id\":\"%s\",\"decision\":\"approve_once\",\"reason\":\"stdin ok\"}' \"$id\" ;; *) exit 1 ;; esac"]
"#,
        )
        .unwrap();
        let cfg = config::resolve_config(
            &cli,
            Some(settings),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();

        let hook_flag = cli_reviewer(
            &cfg,
            "with_flag",
            Path::new("sh"),
            &[
                "--sys".into(),
                "{system_prompt}".into(),
                "-c".into(),
                "developer_instructions={system_prompt_toml}".into(),
            ],
            &[],
            None,
        )
        .unwrap();
        assert!(hook_flag.stdin_prefix.is_none());
        assert_eq!(hook_flag.args[1], REVIEW_SYSTEM_PROMPT);
        let parsed_toml: toml::Table = toml::from_str(&hook_flag.args[3]).unwrap();
        assert_eq!(
            parsed_toml["developer_instructions"].as_str(),
            Some(REVIEW_SYSTEM_PROMPT)
        );

        let hook_stdin = cli_reviewer(&cfg, "stdin_only", Path::new("sh"), &[], &[], None).unwrap();
        assert!(
            hook_stdin
                .stdin_prefix
                .as_deref()
                .is_some_and(|p| p.contains(REVIEW_SYSTEM_PROMPT))
        );

        let a1 = dry_run_test(&cfg, &ModelCatalog::builtin(), "with_flag")
            .await
            .unwrap();
        assert_eq!(a1.outcome, ReviewOutcome::ApproveOnce);
        assert_eq!(a1.reason, "flag ok");

        let a2 = dry_run_test(&cfg, &ModelCatalog::builtin(), "stdin_only")
            .await
            .unwrap();
        assert_eq!(a2.outcome, ReviewOutcome::ApproveOnce);
        assert_eq!(a2.reason, "stdin ok");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approver_cli_add_remove_and_verbose_errors() {
        let ws = tempfile::tempdir().unwrap();
        let cli = LaunchOptions {
            ..LaunchOptions::new(ws.path())
        };
        let cfg =
            config::resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)
                .unwrap();

        let err = dry_run_test_cli_verbose(
            &cfg,
            "broken",
            Path::new("sh"),
            &[
                "-c".into(),
                "echo 'unknown option --nope' >&2; exit 2".into(),
            ],
            &[],
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unknown option --nope"));

        let cfg_file = ws.path().join("config.toml");
        std::fs::write(
            &cfg_file,
            "# user comment\n[approval]\nprovider = \"human\"\n",
        )
        .unwrap();
        let profile = build_validated_cli_profile(
            &cfg,
            "my-cli",
            PathBuf::from("sh"),
            vec!["-c".into(), "true".into()],
            vec![],
            None,
        )
        .unwrap();
        let saved =
            config::upsert_approver_profile(&cfg_file, "my-cli", Some(&profile), false).unwrap();
        assert_eq!(saved.approval.as_ref().unwrap().provider, "human");
        assert!(
            saved
                .approval
                .as_ref()
                .unwrap()
                .providers
                .contains_key("my-cli")
        );
        let saved =
            config::upsert_approver_profile(&cfg_file, "my-cli", Some(&profile), true).unwrap();
        assert_eq!(saved.approval.as_ref().unwrap().provider, "my-cli");
        assert!(config::remove_approver_profile(&cfg_file, "my-cli").unwrap());
        let after = config::load_toml_file(&cfg_file).unwrap().unwrap();
        assert_eq!(after.approval.as_ref().unwrap().provider, "human");
        assert!(
            !after
                .approval
                .as_ref()
                .unwrap()
                .providers
                .contains_key("my-cli")
        );
        assert!(
            std::fs::read_to_string(&cfg_file)
                .unwrap()
                .contains("# user comment")
        );
    }
}
