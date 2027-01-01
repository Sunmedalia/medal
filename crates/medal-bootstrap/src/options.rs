use medal_core::ThinkingConfig;
use medal_protocol::PolicyMode;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    WorkspaceWrite,
    ReadOnly,
    DangerFullAccess,
}

/// Explicit overrides above file configuration. Use an absolute workspace when embedding.
#[derive(Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct LaunchOptions {
    pub workspace: PathBuf,
    pub config: Option<PathBuf>,
    pub trust_project_config: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub mode: Option<PolicyMode>,
    pub approver: Option<String>,
    pub effort: Option<ThinkingConfig>,
    pub sandbox: Option<SandboxMode>,
    pub no_sandbox: bool,
    pub full_auto: bool,
    pub yolo: bool,
    pub session_dir: Option<PathBuf>,
    pub max_turns: Option<usize>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub no_memory: bool,
    pub no_skills: bool,
    pub ephemeral: bool,
    pub fullscreen: bool,

    /// Skip active reviewer validation only for configuration repair and diagnostics.
    pub diagnostics_only: bool,
    pub auto_approve: bool,
}
impl LaunchOptions {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            ..Self::default()
        }
    }
}
impl std::fmt::Debug for LaunchOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchOptions")
            .field("workspace", &self.workspace)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}
