//! Inject the host shell into the application prompt.
pub use medal_app::prompt::{
    DEFAULT_SYSTEM_PROMPT, WorkspaceEnvironment, format_workspace_context,
};
use medal_app::sandbox::SandboxPreferences;
use medal_tools::preferred_shell;
use std::path::Path;
pub fn collect_workspace_environment(root: &Path, sandbox_enabled: bool) -> WorkspaceEnvironment {
    medal_app::prompt::collect_workspace_environment(root, sandbox_enabled, preferred_shell())
}
pub fn compose_default_base_prompt(root: &Path, sandbox_enabled: bool) -> String {
    medal_app::prompt::compose_default_base_prompt(root, sandbox_enabled, preferred_shell())
}
pub fn compose_default_base_prompt_with_prefs(
    root: &Path,
    sandbox_enabled: bool,
    prefs: &SandboxPreferences,
    read_only: bool,
) -> String {
    let summary = sandbox_enabled.then(|| prefs.prompt_boundary_summary(read_only));
    medal_app::prompt::compose_default_base_prompt_with_sandbox(
        root,
        sandbox_enabled,
        summary,
        preferred_shell(),
    )
}
