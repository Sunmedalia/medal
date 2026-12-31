//! Resolve local reviewer CLIs outside writable paths, with a minimal environment.
use super::{CliError, ResolvedConfig, trusted_path};
use medal_app::approval::CommandReviewer;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

pub(super) fn command(
    cfg: &ResolvedConfig,
    command: Option<&Path>,
    binary: &str,
    config_env: &str,
) -> Result<CommandReviewer, CliError> {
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
            .map(|dir| dir.join(binary))
            .find_map(|p| trusted_path(cfg, &p).ok())
            .ok_or_else(|| CliError::Config(format!(
                "{binary} not found outside the workspace. Install {binary} or set the absolute command in your approval profile."
            )))?
    };
    let search_path = std::env::join_paths(dirs).map_err(|e| CliError::Config(e.to_string()))?;
    Ok(CommandReviewer {
        name: binary.into(),
        executable,
        args: Vec::new(),
        pass_env: vec!["HOME".into(), config_env.into()],
        search_path: Some(search_path),
    })
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 256
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub(super) async fn catalog(hook: &CommandReviewer, args: &[&str]) -> Result<Vec<u8>, CliError> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let mut process = hook
        .process()
        .map_err(|e| CliError::Config(e.to_string()))?;
    let mut child = process.args(args).stdin(Stdio::null()).spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| CliError::Config("missing catalog output".into()))?
        .take(MAX_BYTES + 1);
    let mut bytes = Vec::new();
    let lookup = async {
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > MAX_BYTES || !child.wait().await?.success() {
            return Err(CliError::Config(format!(
                "Model lookup failed. Check `{} {}`.",
                hook.name,
                args.join(" ")
            )));
        }
        Ok(bytes)
    };
    tokio::time::timeout(Duration::from_secs(6), lookup)
        .await
        .map_err(|_| CliError::Config(format!("{} model lookup timed out", hook.name)))?
}
