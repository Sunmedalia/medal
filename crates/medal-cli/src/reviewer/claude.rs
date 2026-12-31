//! Claude Code owns its authentication. Only stdin carries the untrusted JSON request.
use super::{CliError, ResolvedConfig, external};
use medal_app::approval::{CommandReviewer, REVIEW_SYSTEM_PROMPT};
use std::path::{Path, PathBuf};

fn base(cfg: &ResolvedConfig, command: Option<&Path>) -> Result<CommandReviewer, CliError> {
    external::command(cfg, command, "claude", "CLAUDE_CONFIG_DIR")
}

pub(crate) fn executable(
    cfg: &ResolvedConfig,
    command: Option<&Path>,
) -> Result<PathBuf, CliError> {
    Ok(base(cfg, command)?.executable)
}

pub(crate) fn models() -> Vec<(String, String)> {
    ["haiku", "sonnet", "opus"]
        .into_iter()
        .map(|alias| ("claude".to_owned(), alias.to_owned()))
        .collect()
}

fn review_args(model: &str) -> Result<Vec<String>, CliError> {
    if !external::valid_id(model) {
        return Err(CliError::Config("invalid Claude model".into()));
    }
    Ok([
        "--print",
        "--no-session-persistence",
        "--tools",
        "",
        "--disable-slash-commands",
        "--strict-mcp-config",
        "--setting-sources",
        "",
        "--permission-mode",
        "dontAsk",
        "--permission-prompts",
        "none",
        "--output-format",
        "text",
        "--system-prompt",
        REVIEW_SYSTEM_PROMPT,
        "--model",
        model,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect())
}

pub(super) fn reviewer(
    cfg: &ResolvedConfig,
    name: &str,
    command: Option<&Path>,
    model: &str,
) -> Result<CommandReviewer, CliError> {
    let mut hook = base(cfg, command)?;
    hook.name = format!("{name} (Claude · {model})");
    hook.args = review_args(model)?;
    Ok(hook)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_reviewer_disables_tools_persistence_and_project_settings() {
        assert!(review_args("--bad").is_err());
        let args = review_args("haiku").unwrap();
        assert!(args.iter().any(|s| s == "--print"));
        assert!(args.iter().any(|s| s == "--no-session-persistence"));
        assert!(args.iter().any(|s| s == "--disable-slash-commands"));
        assert!(args.iter().any(|s| s == "--strict-mcp-config"));
        for pair in [
            ["--tools", ""],
            ["--setting-sources", ""],
            ["--permission-mode", "dontAsk"],
            ["--permission-prompts", "none"],
            ["--system-prompt", REVIEW_SYSTEM_PROMPT],
            ["--model", "haiku"],
        ] {
            assert!(args.windows(2).any(|w| w == pair), "missing pair {pair:?}");
        }
    }
}
