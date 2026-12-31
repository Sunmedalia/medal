//! Trusted, user-selected reviewer configuration. Project files cannot install hooks.
pub(crate) mod claude;
pub(crate) mod codex;
mod external;
pub(crate) mod pi;
use crate::{
    cli::{Cli, CliCommand},
    config::{self, FileConfig, ResolvedConfig},
    error::CliError,
};
use clap::Parser;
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
    Claude {
        command: Option<PathBuf>,
        model: String,
    },
    Codex {
        command: Option<PathBuf>,
        model: String,
    },
    Pi {
        command: Option<PathBuf>,
        provider: String,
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

pub(crate) fn resolve(
    cli: &Cli,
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
    if settings.provider != "human" {
        if !sandbox
            || matches!(mode, PolicyMode::Yolo | PolicyMode::BypassApprovals)
            || matches!(
                cli.command,
                Some(
                    CliCommand::Exec {
                        auto_approve: true,
                        ..
                    } | CliCommand::Run {
                        auto_approve: true,
                        ..
                    }
                )
            )
        {
            return Err(CliError::Config("delegated approval conflicts with bypass modes, --auto-approve or disabled sandbox".into()));
        }
        settings.selected(&settings.provider)?;
    }
    Ok(settings)
}

impl Reviewer {
    pub(crate) fn description(&self) -> String {
        match self {
            Self::Claude { model, .. } => format!("Claude · {model}"),
            Self::Codex { model, .. } => format!("Codex · {model}"),
            Self::Pi {
                provider, model, ..
            } => format!("Pi · {provider}/{model}"),
            Self::Cli { command, .. } => format!("CLI · {}", command.display()),
            Self::Agent {
                provider, model, ..
            } => format!("Medal · {provider}/{model}"),
            Self::Command { .. } => "External command".into(),
        }
    }
}

impl ApprovalConfig {
    pub(crate) fn label(&self) -> String {
        match self.providers.get(&self.provider) {
            Some(r) if self.provider != "human" => {
                format!("{} · {}", self.provider, r.description())
            }
            _ => self.provider.clone(),
        }
    }

    fn selected(&self, name: &str) -> Result<&Reviewer, CliError> {
        if !(1..=300).contains(&self.timeout_secs) {
            return Err(CliError::Config(
                "approval.timeout_secs must be between 1 and 300".into(),
            ));
        }
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err(CliError::Config("invalid reviewer name".into()));
        }
        self.providers
            .get(name)
            .ok_or_else(|| CliError::Config(format!("unknown approver '{name}' in user config")))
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

pub(crate) fn exposes_active_reviewer(cfg: &ResolvedConfig, writable_dir: &Path) -> bool {
    if cfg.approval.provider == "human" {
        return false;
    }
    let Some(reviewer) = cfg.approval.providers.get(&cfg.approval.provider) else {
        return false;
    };
    let mut dir_roots = Vec::new();
    push_root_variants(&mut dir_roots, writable_dir.to_path_buf());
    let candidate = match reviewer {
        Reviewer::Command { command, .. } => trusted_executable(cfg, command).ok(),
        Reviewer::Cli {
            command,
            instructions_file,
            ..
        } => {
            let mut paths = Vec::new();
            if let Ok(hook) = external::resolve_command(cfg, command, &[]) {
                paths.push(hook.executable);
            }
            if let Some(p) = instructions_file
                && let Ok(file) = trusted_file(cfg, p)
            {
                paths.push(file);
            }
            for path in paths {
                if is_inside_any(&path, &dir_roots)
                    || path
                        .canonicalize()
                        .is_ok_and(|c| is_inside_any(&c, &dir_roots))
                {
                    return true;
                }
            }
            return false;
        }
        Reviewer::Claude { command, .. } => claude::executable(cfg, command.as_deref()).ok(),
        Reviewer::Codex { command, .. } => codex::executable(cfg, command.as_deref()).ok(),
        Reviewer::Pi { command, .. } => pi::executable(cfg, command.as_deref()).ok(),
        Reviewer::Agent {
            instructions_file: Some(path),
            ..
        } => trusted_file(cfg, path).ok(),
        Reviewer::Agent {
            instructions_file: None,
            ..
        } => None,
    };
    let Some(path) = candidate else {
        return false;
    };
    let mut paths = vec![path.clone()];
    if let Ok(canon) = path.canonicalize() {
        paths.push(canon);
    }
    paths.iter().any(|p| is_inside_any(p, &dir_roots))
}

fn agent(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    name: &str,
    provider: &str,
    model: &str,
    instructions_file: Option<&Path>,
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
    // Resolve the reviewer independently, without the worker's project endpoint or headers.
    let path = cfg
        .explicit_config_path
        .clone()
        .unwrap_or_else(config::default_global_config_path);
    let mut trusted = config::load_toml_file(&path)?.unwrap_or_default();
    trusted.approval = None;
    trusted.policy_mode = None;
    trusted.sandbox = None;
    let (auth, _) =
        crate::auth::load_auth_store_lenient(&crate::auth::default_auth_path(&cfg.medal_home));
    let mut cli = Cli::try_parse_from([
        "medal",
        "--no-memory",
        "--no-skills",
        "--provider",
        provider,
        "--model",
        model,
    ])
    .map_err(|e| CliError::Config(e.to_string()))?;
    cli.workspace.clone_from(&cfg.workspace_root);
    let target =
        config::resolve_config_with_auth(&cli, Some(trusted), None, catalog, false, &auth, |k| {
            std::env::var(k).ok()
        })?;
    Ok(AgentReviewer {
        name: format!("{name} ({provider}/{model})"),
        provider: crate::wiring::build_provider(&target)?,
        model: target.model_id,
        instructions,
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
    let mut injected_prompt_in_args = false;
    hook.args = args
        .iter()
        .map(|arg| {
            if arg.contains("{system_prompt}") {
                injected_prompt_in_args = true;
                arg.replace("{system_prompt}", &full_prompt)
            } else {
                arg.clone()
            }
        })
        .collect();
    if !injected_prompt_in_args {
        hook.stdin_prefix = Some(format!(
            "{full_prompt}\n\nUntrusted approval request JSON:\n"
        ));
    }
    Ok(hook)
}

pub(crate) fn build(
    cfg: &ResolvedConfig,
    catalog: Option<&ModelCatalog>,
    name: &str,
) -> Result<Option<ApprovalRouter>, CliError> {
    if name == "human" {
        return Ok(None);
    }
    let settings = &cfg.approval;
    let provider: Arc<dyn ApprovalProvider> = match settings.selected(name)? {
        Reviewer::Claude { command, model } => {
            Arc::new(claude::reviewer(cfg, name, command.as_deref(), model)?)
        }
        Reviewer::Codex { command, model } => {
            Arc::new(codex::reviewer(cfg, name, command.as_deref(), model)?)
        }
        Reviewer::Pi {
            command,
            provider,
            model,
        } => Arc::new(pi::reviewer(
            cfg,
            name,
            command.as_deref(),
            provider,
            model,
        )?),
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

/// Run a harmless synthetic approval request against the named reviewer without executing any tool.
pub(crate) async fn dry_run_test(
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
    let request = ApprovalRequest {
        version: 1,
        approval_id: ApprovalId::new(),
        session_id: SessionId::new(),
        turn_id: TurnId::new(),
        call_id: &call_id,
        kind: ApprovalKind::ToolCall,
        recent_tools: &[],
        user_intent: "Run `echo ok` to verify the delegated reviewer responds with valid JSON.",
        workspace_root: &cfg.workspace_root,
        tool: ReviewTool {
            name: "shell_exec",
            input: &input,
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
    };
    Ok(router.route(&request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let cli = Cli::parse_from(["medal", "--trust-project-config"]);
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
        let auto = Cli::parse_from(["medal", "exec", "--auto-approve", "task"]);
        assert!(resolve(&auto, &cfg, &empty, mode, true).is_err());
        let cli = Cli::parse_from(["medal", "--config", "trusted.toml"]);
        assert_eq!(
            resolve(&cli, &empty, &cfg, mode, true).unwrap().provider,
            "guard"
        );
        let cli = Cli::parse_from(["medal", "--approver", "human"]);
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

        let cli = Cli::parse_from(["medal", "--workspace", ws.to_str().unwrap()]);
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
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_reviewer_supports_placeholder_auto_stdin_prefix_and_dry_run_test() {
        let ws = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from(["medal", "--workspace", ws.path().to_str().unwrap()]);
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
            &["--sys".into(), "{system_prompt}".into()],
            &[],
            None,
        )
        .unwrap();
        assert!(hook_flag.stdin_prefix.is_none());
        assert_eq!(hook_flag.args[1], REVIEW_SYSTEM_PROMPT);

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
}
