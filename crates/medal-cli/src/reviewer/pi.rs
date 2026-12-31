//! Pi owns its catalog and credentials. Do not load workspace resources or tools.
use super::{CliError, ResolvedConfig, trusted_path};
use medal_app::approval::{CommandReviewer, REVIEW_SYSTEM_PROMPT};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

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
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&paths)
        .filter(|path| path.is_absolute())
        .filter_map(|path| path.canonicalize().ok())
        .filter(|path| {
            !path.starts_with(&cfg.workspace_root)
                && !cfg
                    .sandbox_prefs
                    .extra_writable_paths
                    .iter()
                    .any(|p| p.canonicalize().is_ok_and(|p| path.starts_with(p)))
        })
        .collect::<Vec<_>>();
    let executable = if let Some(path) = command {
        trusted_path(cfg, path)?
    } else {
        dirs.iter()
            .map(|dir| dir.join("pi"))
            .find_map(|p| trusted_path(cfg, &p).ok())
            .ok_or_else(|| CliError::Config(
                "Pi not found outside the workspace. Install pi or set the absolute command in your approval profile.".into()
            ))?
    };
    let search_path = std::env::join_paths(dirs).map_err(|e| CliError::Config(e.to_string()))?;
    Ok(CommandReviewer {
        name: "pi".into(),
        executable,
        args: FLAGS.iter().map(|s| (*s).to_owned()).collect(),
        pass_env: vec!["HOME".into(), "PI_CODING_AGENT_DIR".into()],
        search_path: Some(search_path),
    })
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

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 256
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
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
    let mut process = hook
        .process()
        .map_err(|e| CliError::Config(e.to_string()))?;
    process.arg("--list-models").stdin(Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(6), process.output())
        .await
        .map_err(|_| CliError::Config("Pi model lookup timed out".into()))??;
    let models = parse_models(&String::from_utf8_lossy(&output.stdout));
    if !output.status.success() || models.is_empty() {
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
