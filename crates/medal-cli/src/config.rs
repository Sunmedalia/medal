//! Translate terminal arguments into the shared launch configuration.
use crate::auth::AuthStore;
use crate::cli::Cli;
use crate::cli::{CliCommand, SandboxModeArg};
use crate::error::CliError;
pub use medal_bootstrap::config::*;
use medal_bootstrap::{LaunchOptions, SandboxMode};
use medal_provider::ModelCatalog;
impl From<&Cli> for LaunchOptions {
    fn from(cli: &Cli) -> Self {
        Self {
            workspace: cli.workspace.clone(),
            config: cli.config.clone(),
            trust_project_config: cli.trust_project_config,
            provider: cli.provider.clone(),
            model: cli.model.clone(),
            base_url: cli.base_url.clone(),
            mode: cli.mode.map(Into::into),
            approver: cli.approver.clone(),
            effort: cli.effort.map(Into::into),
            sandbox: cli.sandbox.map(|m| match m {
                SandboxModeArg::WorkspaceWrite => SandboxMode::WorkspaceWrite,
                SandboxModeArg::ReadOnly => SandboxMode::ReadOnly,
                SandboxModeArg::DangerFullAccess => SandboxMode::DangerFullAccess,
            }),
            no_sandbox: cli.no_sandbox,
            full_auto: cli.full_auto,
            yolo: cli.yolo,
            session_dir: cli.session_dir.clone(),
            max_turns: cli.max_turns,
            system_prompt: cli.system_prompt.clone(),
            append_system_prompt: cli.append_system_prompt.clone(),
            no_memory: cli.no_memory,
            no_skills: cli.no_skills,
            ephemeral: cli.ephemeral,
            fullscreen: cli.fullscreen,

            diagnostics_only: !cli.is_session_execution(),
            auto_approve: matches!(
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
            ),
        }
    }
}
pub fn resolve_config(
    cli: &Cli,
    global: Option<FileConfig>,
    project: Option<FileConfig>,
    catalog: &ModelCatalog,
    color: bool,
    env: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    medal_bootstrap::config::resolve_config(&cli.into(), global, project, catalog, color, env)
}
pub fn resolve_config_with_auth(
    cli: &Cli,
    global: Option<FileConfig>,
    project: Option<FileConfig>,
    catalog: &ModelCatalog,
    color: bool,
    auth: &AuthStore,
    env: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    medal_bootstrap::config::resolve_config_with_auth(
        &cli.into(),
        global,
        project,
        catalog,
        color,
        auth,
        env,
    )
}
#[cfg(test)]
mod tests;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use medal_core::{PolicyRule, ReasoningEffort, ThinkingConfig};
#[cfg(test)]
use medal_protocol::{PolicyMode, SessionEntry, SessionId, TodoItem};
#[cfg(test)]
use medal_provider::WireProtocol;
