//! Resolve local reviewer CLIs outside writable paths, with a minimal non-secret environment.
use super::{CliError, ResolvedConfig, is_inside_any, trusted_executable, writable_roots};
use medal_app::approval::CommandReviewer;
use std::path::{Component, Path, PathBuf};

const SAFE_BASE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
];

fn trusted_path_dirs(cfg: &ResolvedConfig) -> Vec<PathBuf> {
    let roots = writable_roots(cfg);
    let paths = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&paths)
        .filter(|path| path.is_absolute())
        .filter_map(|path| path.canonicalize().ok())
        .filter(|path| !is_inside_any(path, &roots))
        .collect()
}

pub(super) fn resolve_command(
    cfg: &ResolvedConfig,
    command: &Path,
    extra_pass_env: &[String],
) -> Result<CommandReviewer, CliError> {
    let dirs = trusted_path_dirs(cfg);
    let is_bare_name = !command.is_absolute()
        && matches!(
            command.components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(name)] if *name != "~"
        );
    let executable = if is_bare_name {
        dirs.iter()
            .map(|dir| dir.join(command))
            .find_map(|p| trusted_executable(cfg, &p).ok())
            .ok_or_else(|| {
                CliError::Config(format!(
                    "'{}' not found outside writable paths. Install it or set an absolute path.",
                    command.display()
                ))
            })?
    } else {
        trusted_executable(cfg, command)?
    };
    let search_path = std::env::join_paths(dirs).map_err(|e| CliError::Config(e.to_string()))?;
    let mut pass_env: Vec<String> = SAFE_BASE_ENV.iter().map(|s| (*s).to_owned()).collect();
    for name in extra_pass_env {
        if !pass_env.contains(name) {
            pass_env.push(name.clone());
        }
    }
    Ok(CommandReviewer {
        name: command.display().to_string(),
        executable,
        args: Vec::new(),
        pass_env,
        search_path: Some(search_path),
        stdin_prefix: None,
    })
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 256
        && !id.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}
