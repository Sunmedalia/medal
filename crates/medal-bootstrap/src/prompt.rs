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

/// Rebuild sandbox instructions after a mode change, preserving user-supplied prompts.
pub fn rebuild_default_system_prompt(cfg: &mut crate::config::ResolvedConfig) -> bool {
    if !cfg.using_default_system_prompt {
        return false;
    }
    cfg.base_system_prompt = compose_default_base_prompt_with_prefs(
        &cfg.workspace_root,
        cfg.sandbox_enabled,
        &cfg.sandbox_prefs,
        cfg.read_only,
    );
    cfg.system_prompt = crate::memory::compose_system_prompt_with_skills(
        &cfg.base_system_prompt,
        cfg.append_system_prompt.as_deref(),
        &cfg.memory_files,
        &cfg.skills,
    );
    true
}

/// Discover memory and skills into a private candidate before installing tools or prompts.
pub fn refresh_context(cfg: &mut crate::config::ResolvedConfig) {
    cfg.memory_files = if cfg.load_project_memory {
        crate::memory::discover_memory_files(&cfg.medal_home, &cfg.workspace_root)
    } else {
        Vec::new()
    };
    cfg.skills = if cfg.load_skills {
        crate::skills::discover_skills(&cfg.medal_home, &cfg.workspace_root)
    } else {
        Vec::new()
    };
    if !rebuild_default_system_prompt(cfg) {
        cfg.system_prompt = crate::memory::compose_system_prompt_with_skills(
            &cfg.base_system_prompt,
            cfg.append_system_prompt.as_deref(),
            &cfg.memory_files,
            &cfg.skills,
        );
    }
}
