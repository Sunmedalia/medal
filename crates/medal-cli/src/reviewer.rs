//! Trusted, user-selected reviewer configuration. Project files cannot install hooks.
pub(crate) mod codex;
mod external;
pub(crate) mod pi;
use crate::{
    cli::{Cli, CliCommand},
    config::{self, FileConfig, ResolvedConfig},
    error::CliError,
};
use clap::Parser;
use medal_app::approval::{AgentReviewer, CommandReviewer};
use medal_core::approval::{ApprovalProvider, ApprovalRouter};
use medal_protocol::{PolicyMode, policy::ReviewOutcome};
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reviewer {
    Codex {
        command: Option<PathBuf>,
        model: String,
    },
    Pi {
        command: Option<PathBuf>,
        provider: String,
        model: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
            Self::Codex { model, .. } => format!("Codex · {model}"),
            Self::Pi {
                provider, model, ..
            } => format!("Pi · {provider}/{model}"),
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

fn trusted_path(cfg: &ResolvedConfig, path: &Path) -> Result<PathBuf, CliError> {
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
    let real = expanded.canonicalize()?;
    if !real.is_file()
        || real.starts_with(&cfg.workspace_root)
        || cfg
            .sandbox_prefs
            .extra_writable_paths
            .iter()
            .any(|p| p.canonicalize().is_ok_and(|p| real.starts_with(p)))
    {
        return Err(CliError::Config(
            "reviewer must be a trusted file outside writable workspace paths".into(),
        ));
    }
    Ok(real)
}

fn agent(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    name: &str,
    provider: &str,
    model: &str,
    instructions_file: Option<&Path>,
) -> Result<AgentReviewer, CliError> {
    let instructions = instructions_file
        .map(|p| trusted_path(cfg, p).and_then(|path| Ok(std::fs::read_to_string(path)?)))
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
    let mut cli = Cli::try_parse_from(["medal", "--provider", provider, "--model", model])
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
        Reviewer::Command {
            command,
            args,
            pass_env,
        } => Arc::new(CommandReviewer {
            name: name.to_owned(),
            executable: trusted_path(cfg, command)?,
            args: args.clone(),
            pass_env: pass_env.clone(),
            search_path: None,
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
}
