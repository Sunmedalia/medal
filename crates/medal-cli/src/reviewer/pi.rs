//! Pi owns its catalog and credentials. Do not load workspace resources or tools.
use super::{
    CliError, ResolvedConfig,
    external::{self, valid_id},
};
use medal_app::approval::{CommandReviewer, REVIEW_SYSTEM_PROMPT};
use std::path::{Path, PathBuf};

const FLAGS: &[&str] = &[
    "--offline",
    "--no-approve",
    "--no-session",
    "--no-tools",
    "--no-extensions",
    "--no-mcp",
    "--no-skills",
    "--no-prompt-templates",
    "--no-context-files",
    "--no-themes",
];

fn base(cfg: &ResolvedConfig, command: Option<&Path>) -> Result<CommandReviewer, CliError> {
    let mut hook = external::command(cfg, command, "pi", "PI_CODING_AGENT_DIR")?;
    hook.args.extend(FLAGS.iter().map(|s| (*s).to_owned()));
    Ok(hook)
}

pub(super) fn reviewer(
    cfg: &ResolvedConfig,
    name: &str,
    command: Option<&Path>,
    provider: &str,
    model: &str,
) -> Result<CommandReviewer, CliError> {
    if !valid_id(provider) || !valid_id(model) {
        return Err(CliError::Config("invalid Pi model or provider".into()));
    }
    let mut hook = base(cfg, command)?;
    hook.name = format!("{name} (Pi · {provider}/{model})");
    hook.args.extend(
        [
            "--provider",
            provider,
            "--model",
            model,
            "--thinking",
            "off",
            "--system-prompt",
            REVIEW_SYSTEM_PROMPT,
            "--print",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    Ok(hook)
}

fn parse_models(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let provider = fields.next()?;
            let model = fields.next()?;
            if provider == "provider"
                || !valid_id(provider)
                || !valid_id(model)
                || fields.count() < 4
            {
                return None;
            }
            Some((provider.to_owned(), model.to_owned()))
        })
        .collect()
}

pub(crate) fn executable(
    cfg: &ResolvedConfig,
    command: Option<&Path>,
) -> Result<PathBuf, CliError> {
    Ok(base(cfg, command)?.executable)
}

pub(crate) async fn models(
    cfg: &ResolvedConfig,
    command: Option<&Path>,
) -> Result<Vec<(String, String)>, CliError> {
    let hook = base(cfg, command)?;
    let bytes = external::catalog(&hook, &["--list-models"]).await?;
    let models = parse_models(&String::from_utf8_lossy(&bytes));
    if models.is_empty() {
        return Err(CliError::Config(
            "Pi returned no usable models. Check pi --list-models and pi auth login.".into(),
        ));
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pi_catalog_preserves_nested_model_ids() {
        let list = parse_models(
            "provider model context max-out thinking images\nexample team/model-v1 128K 8K yes no\n",
        );
        assert_eq!(list, [("example".to_owned(), "team/model-v1".to_owned())]);
    }
}
