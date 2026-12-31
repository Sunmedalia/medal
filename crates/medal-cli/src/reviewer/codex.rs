//! Codex owns authentication and the model catalog. Only stdin carries the request.
use super::{CliError, ResolvedConfig, external};
use medal_app::approval::{CommandReviewer, REVIEW_SYSTEM_PROMPT};
use serde::Deserialize;
use std::path::{Path, PathBuf};

fn base(cfg: &ResolvedConfig, command: Option<&Path>) -> Result<CommandReviewer, CliError> {
    external::command(cfg, command, "codex", "CODEX_HOME")
}

pub(crate) fn executable(
    cfg: &ResolvedConfig,
    command: Option<&Path>,
) -> Result<PathBuf, CliError> {
    Ok(base(cfg, command)?.executable)
}

fn review_args(model: &str) -> Result<Vec<String>, CliError> {
    if !external::valid_id(model) {
        return Err(CliError::Config("invalid Codex model".into()));
    }
    // Keep the fixed instructions separate from the untrusted JSON sent on stdin.
    let instructions = format!(
        "developer_instructions={}",
        toml::Value::String(REVIEW_SYSTEM_PROMPT.into())
    );
    Ok([
        "exec",
        "--ignore-user-config",
        "--ignore-rules",
        "--skip-git-repo-check",
        "--ephemeral",
        "--sandbox",
        "read-only",
        "--web-search",
        "disabled",
        "--no-read-memories",
        "--no-subagents",
        "--disable",
        "shell_tool",
        "--disable",
        "unified_exec",
        "--disable",
        "apps",
        "--disable",
        "plugins",
        "--disable",
        "hooks",
        "--disable",
        "image_generation",
        "--disable",
        "multi_agent_v2",
        "-c",
        "approval_policy=\"never\"",
        "-c",
        "project_doc_max_bytes=0",
        "-c",
        &instructions,
        "--model",
        model,
        "-",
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
    hook.name = format!("{name} (Codex · {model})");
    hook.args = review_args(model)?;
    Ok(hook)
}

fn parse_models(bytes: &[u8]) -> Result<Vec<(String, String)>, CliError> {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        slug: String,
        visibility: String,
    }
    let catalog: Catalog = serde_json::from_slice(bytes)
        .map_err(|_| CliError::Config("Invalid catalog from codex debug models".into()))?;
    let models: Vec<_> = catalog
        .models
        .into_iter()
        .filter(|m| m.visibility == "list" && external::valid_id(&m.slug))
        .map(|m| ("codex".into(), m.slug))
        .collect();
    if models.is_empty() {
        return Err(CliError::Config(
            "No visible Codex models. Check codex login status and codex debug models.".into(),
        ));
    }
    Ok(models)
}

pub(crate) async fn models(
    cfg: &ResolvedConfig,
    command: Option<&Path>,
) -> Result<Vec<(String, String)>, CliError> {
    let hook = base(cfg, command)?;
    parse_models(&external::catalog(&hook, &["debug", "models"]).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_only_offers_visible_model_ids() {
        let raw = br#"{"models":[
            {"slug":"example","visibility":"list","display_name":"Example"},
            {"slug":"internal","visibility":"hide"},
            {"slug":"--flag","visibility":"list"},
            {"slug":"two words","visibility":"list"}
        ]}"#;
        assert_eq!(
            parse_models(raw).unwrap(),
            [("codex".to_owned(), "example".to_owned())]
        );
        assert!(parse_models(br#"{"models":[]}"#).is_err());
        assert!(parse_models(b"unavailable").is_err());
    }

    #[test]
    fn reviewer_is_read_only_and_takes_untrusted_input_on_stdin() {
        assert!(review_args("--trust").is_err());
        let args = review_args("example").unwrap();
        assert!(args.ends_with(&["--model".into(), "example".into(), "-".into()]));
        assert!(args.iter().any(|s| s == "--ignore-user-config"));
        assert!(args.iter().any(|s| s == "--ephemeral"));
        for pair in [
            ["--sandbox", "read-only"],
            ["--web-search", "disabled"],
            ["--disable", "shell_tool"],
            ["--disable", "hooks"],
        ] {
            assert!(args.windows(2).any(|w| w == pair));
        }
        let prompt = args
            .iter()
            .find(|arg| arg.starts_with("developer_instructions="))
            .unwrap();
        let parsed: toml::Table = toml::from_str(prompt).unwrap();
        assert_eq!(
            parsed["developer_instructions"].as_str(),
            Some(REVIEW_SYSTEM_PROMPT)
        );
    }
}
