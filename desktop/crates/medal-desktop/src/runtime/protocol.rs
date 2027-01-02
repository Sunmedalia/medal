//! Frozen bridge protocol between the GPUI main thread and background Tokio `SessionBridge` actors.
//!
//! All messages crossing the UI ↔ runtime boundary are plain owned values so neither side ever
//! shares locks or touches the other's executor.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use medal_app::auth::ProviderAuthUpdate;
use medal_app::resume::ResumeConfig;
use medal_app::sandbox::{SandboxPolicyUpdate, SandboxPreferences};
use medal_app::workspace::Status as WorkspaceChangeStatus;
use medal_bootstrap::config::CustomModelConfig;
use medal_bootstrap::reviewer::{ApprovalConfig, Reviewer};
use medal_core::{CacheTtl, PolicyRule, RewindPoint, SessionStatus};
use medal_protocol::model::ModelOption;
use medal_protocol::{
    AgentEvent, ApprovalDecision, EntryId, ModelPricing, PolicyMode, ReasoningEffort, SessionEntry,
    SessionId, SessionMeta, ThinkingConfig, ToolCallId, TurnId, UserQuestionResponse, WireProtocol,
};
use medal_tools::BackgroundJobSummary;

pub use medal_bootstrap::client::{
    ApproverTestTarget, DefaultSettingsPatch, RuntimePreferencesPatch,
};

/// Raw image payload pasted directly from the system clipboard (`Cmd+V`).
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardImageData {
    /// MIME type such as `"image/png"` or `"image/jpeg"`.
    pub media_type: String,
    /// Raw encoded image bytes.
    pub bytes: Vec<u8>,
    /// Synthetic filename displayed in the attachment chip (e.g. `"clipboard-1.png"`).
    pub suggested_name: String,
}

impl fmt::Debug for ClipboardImageData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardImageData")
            .field("media_type", &self.media_type)
            .field("suggested_name", &self.suggested_name)
            .field("byte_len", &self.bytes.len())
            .finish()
    }
}

/// An attachment staged in the composer prior to prompt submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentDraft {
    /// A file path dropped from Finder, picked from disk, or referenced via `@path`.
    File {
        /// Absolute or workspace-relative file path.
        path: PathBuf,
        /// Short human-readable filename or relative label for chips.
        display_name: String,
        /// Optional cached byte size for badge display.
        byte_len: Option<u64>,
        /// Optional inferred MIME type (e.g. `"image/png"`, `"application/pdf"`).
        mime_type: Option<String>,
    },
    /// An in-memory image captured from the clipboard.
    ClipboardImage(ClipboardImageData),
}

impl AttachmentDraft {
    /// Short display label rendered inside an attachment chip.
    pub fn display_label(&self) -> &str {
        match self {
            Self::File { display_name, .. } => display_name,
            Self::ClipboardImage(img) => &img.suggested_name,
        }
    }

    /// Whether this draft represents an image attachment.
    pub fn is_image(&self) -> bool {
        match self {
            Self::ClipboardImage(_) => true,
            Self::File {
                mime_type, path, ..
            } => {
                if let Some(mime) = mime_type {
                    return mime.starts_with("image/");
                }
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "png" | "jpg" | "jpeg" | "webp" | "gif"
                        )
                    })
            }
        }
    }
}

/// Restoration readiness status of a single tracked workspace file edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeStatusView {
    /// Working tree matches the tracked post-edit snapshot and can be cleanly restored.
    Ready,
    /// Working tree already matches the pre-edit snapshot.
    Restored,
    /// An external writer modified the file or the edit chain was interrupted.
    Conflict,
}

impl From<WorkspaceChangeStatus> for ChangeStatusView {
    fn from(status: WorkspaceChangeStatus) -> Self {
        match status {
            WorkspaceChangeStatus::Ready => Self::Ready,
            WorkspaceChangeStatus::Restored => Self::Restored,
            WorkspaceChangeStatus::Conflict => Self::Conflict,
        }
    }
}

/// View projection of a single file changed during the active session branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRowView {
    /// 1-based index used by [`UiCommand::PreviewChangeDiff`] and [`UiCommand::RestoreChange`].
    pub index: usize,
    /// Workspace-relative file path.
    pub path: PathBuf,
    /// Current restore readiness status.
    pub status: ChangeStatusView,
    /// First user turn number that touched this file in the queried range.
    pub first_turn: usize,
    /// Latest user turn number that touched this file in the queried range.
    pub last_turn: usize,
    /// Number of tracked mutating tool calls against this file.
    pub edit_count: usize,
    /// Whether an external writer intervened between tracked edits.
    pub interrupted: bool,
    /// Whether the file had no pre-edit snapshot (created during the queried range).
    pub is_created: bool,
}

/// View projection of workspace changes returned by [`medal_app::workspace::Report`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangesSummaryView {
    /// Ordered list of modified files in the active branch.
    pub rows: Vec<ChangeRowView>,
    /// Number of tracked edits missing sidecar snapshots.
    pub missing_snapshots: usize,
    /// Whether an interrupted restore recovery checkpoint is still pending cleanup.
    pub has_pending_restore: bool,
    /// Number of files restored by the most recent restore operation.
    pub restored_count: usize,
}

/// Sidebar summary row for a persisted Medal session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListItem {
    /// Unique session identifier.
    pub id: SessionId,
    /// Display title (explicit rename, first-message preview, or short ID fallback).
    pub title: String,
    /// Active model identifier on the session's active branch.
    pub model: String,
    /// Optional provider identifier on the session's active branch.
    pub provider: Option<String>,
    /// Workspace root directory captured when the session was created.
    pub workspace_root: Option<PathBuf>,
    /// Latest recorded policy mode on the active branch.
    pub policy_mode: Option<PolicyMode>,
    /// Latest recorded reasoning effort on the active branch.
    pub thinking_effort: Option<ReasoningEffort>,
    /// Creation timestamp (UTC Unix milliseconds).
    pub created_at_ms: i64,
    /// Last updated timestamp (UTC Unix milliseconds).
    pub updated_at_ms: i64,
    /// Total persisted DAG entries across all branches.
    pub entry_count: usize,
}

impl From<SessionMeta> for SessionListItem {
    fn from(meta: SessionMeta) -> Self {
        let short_id: String = meta.id.to_string().chars().take(8).collect();
        let fallback_title = format!("Session {short_id}");
        let title = meta
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(fallback_title);
        Self {
            id: meta.id,
            title,
            model: meta.model,
            provider: meta.provider,
            workspace_root: meta.workspace_root.map(PathBuf::from),
            policy_mode: meta.policy_mode,
            thinking_effort: meta.thinking_effort,
            created_at_ms: meta.created_at_ms,
            updated_at_ms: meta.updated_at_ms,
            entry_count: meta.entry_count,
        }
    }
}

/// Model catalog candidate rendered in the `Cmd+P` model picker and settings views.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogModelChoice {
    /// Provider identifier (e.g. `"anthropic"`, `"openai"`, `"deepseek"`).
    pub provider_id: String,
    /// Model identifier within the provider.
    pub model_id: String,
    /// Friendly display name shown in lists.
    pub display_name: String,
    /// Underlying LLM wire protocol.
    pub protocol: WireProtocol,
    /// Context window capacity in tokens.
    pub context_window: u64,
    /// Maximum output tokens per step.
    pub max_output_tokens: u64,
    /// Whether extended thinking / reasoning effort is supported.
    pub supports_thinking: bool,
    /// Optional per-million-token pricing table.
    pub pricing: Option<ModelPricing>,
    /// Whether usable credentials (or a keyless local endpoint) are currently configured.
    pub auth_ready: bool,
    /// Short credential source badge (e.g. `"auth.json"`, `"env"`, `"keychain"`, `"no key"`).
    pub auth_tag: Option<String>,
}

impl CatalogModelChoice {
    /// Canonical `provider/model` identifier used when switching models unambiguously.
    pub fn qualified_id(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }
}

impl From<ModelOption> for CatalogModelChoice {
    fn from(opt: ModelOption) -> Self {
        let pricing = match (opt.input_per_mtok, opt.output_per_mtok) {
            (Some(input_per_mtok), Some(output_per_mtok)) => Some(ModelPricing {
                input_per_mtok,
                output_per_mtok,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            }),
            _ => None,
        };
        Self {
            provider_id: opt.provider_id,
            model_id: opt.model_id,
            display_name: opt.display_name,
            protocol: opt.protocol,
            context_window: opt.context_window,
            max_output_tokens: opt.max_output_tokens,
            supports_thinking: opt.supports_thinking,
            pricing,
            auth_ready: opt.auth_ready,
            auth_tag: opt.auth_tag,
        }
    }
}

/// Sanitized credential summary sent from the bridge to the UI for the Settings / Auth views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAuthSummary {
    /// Normalized lowercase provider ID.
    pub provider_id: String,
    /// Redacted key mask (e.g. `"sk-ant…9f2a"` or `"keychain:anthropic"`).
    pub masked_secret: String,
    /// Optional bound gateway base URL.
    pub base_url: Option<String>,
    /// Optional bound wire protocol.
    pub protocol: Option<WireProtocol>,
    /// Whether the secret is stored in the OS keychain rather than `auth.json`.
    pub is_keychain: bool,
}

/// High-level execution / attention indicator displayed on each workspace tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TabStatus {
    /// Session is idle and ready for input.
    #[default]
    Idle,
    /// An agent turn is actively streaming or executing tools.
    Running,
    /// A tool call is paused awaiting operator approval.
    AwaitingApproval,
    /// An `ask_user` tool call is paused awaiting operator answers.
    AwaitingQuestion,
    /// Session encountered a fatal error or is locked by another process (`SessionBusy`).
    Error,
}

/// Compact view of a discovered Agent Skill for Settings -> Skills & Runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    /// Canonical lowercase skill name.
    pub name: String,
    /// Discovery scope label (e.g. `"builtin"`, `"user:medal"`, `"project:claude"`).
    pub scope: String,
    /// Single-line description shown in lists.
    pub description: String,
    /// Disk path to `SKILL.md` (`None` for embedded built-in skills).
    pub path: Option<PathBuf>,
    /// Heuristic token estimate of this skill's catalog entry.
    pub estimated_tokens: u64,
    /// Whether the user can invoke this skill directly via `/<name>`.
    pub user_invocable: bool,
    /// Whether model auto-discovery is disabled for this skill.
    pub disable_model_invocation: bool,
    /// Whether `SKILL.md` exceeded the size cap and was truncated.
    pub truncated: bool,
}

/// Compact view of a discovered memory/instruction file (`MEDAL.md`, `AGENTS.md`, `CLAUDE.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFileSummary {
    /// Canonical path on disk.
    pub path: PathBuf,
    /// Scope label (`"user"` or `"project"`).
    pub scope: String,
    /// Loaded byte size.
    pub bytes: usize,
    /// Heuristic token estimate.
    pub estimated_tokens: u64,
    /// Whether content was truncated due to instruction budget caps.
    pub truncated: bool,
}

/// Read-only view of effective runtime defaults, guardrails, discovery flags, and `[resume]` prefs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct RuntimePrefsView {
    /// Saved global default provider from `config.toml`, if set.
    pub default_provider: Option<String>,
    /// Saved global default model from `config.toml`, if set.
    pub default_model: Option<String>,
    /// Saved global default effort spec from `config.toml`, if set.
    pub default_effort: Option<String>,
    /// Saved global default policy mode string from `config.toml`, if set.
    pub default_policy_mode: Option<String>,
    /// Effective prompt cache retention TTL.
    pub cache_ttl: CacheTtl,
    /// Whether Agent Skills discovery is enabled.
    pub load_skills: bool,
    /// Whether project memory discovery is enabled.
    pub load_project_memory: bool,
    /// Whether mutating existing files requires a prior `read_file`.
    pub strict_read_before_edit: bool,
    /// Whether hitting step/time limits triggers a final summary step.
    pub synthesize_on_max_steps: bool,
    /// Active max output tokens per model step.
    pub max_tokens: u32,
    /// Explicitly saved `max_tokens` override in global `config.toml`, if any.
    pub saved_max_tokens: Option<u32>,
    /// Active max reasoning steps per turn (`None` = unlimited).
    pub max_turn_steps: Option<usize>,
    /// Active max reasoning steps per subagent (`None` = unlimited).
    pub max_subagent_steps: Option<usize>,
    /// Active max turn wall-clock duration in seconds (`None` = unlimited).
    pub max_turn_duration_secs: Option<u64>,
    /// Active subagent timeout in seconds (`None` = unlimited).
    pub subagent_timeout_secs: Option<u64>,
    /// Explicitly saved `subagent_timeout_secs` override in global `config.toml`, if any.
    pub saved_subagent_timeout_secs: Option<u64>,
    /// Maximum provider retry attempts on transient errors.
    pub max_provider_retries: u32,
    /// Effective `[resume]` restoration preferences.
    pub resume: ResumeConfig,
}

/// Complete live configuration snapshot emitted by `SessionBridge` for Settings and Runtime views.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct ConfigSnapshot {
    /// Active and saved delegated approval configuration (`[approval]`).
    pub approval: ApprovalConfig,
    /// Effective merged OS sandbox preferences (`[sandbox_policy]`).
    pub sandbox_prefs: SandboxPreferences,
    /// Whether OS process sandboxing is currently enabled.
    pub sandbox_enabled: bool,
    /// Whether the session is locked to read-only sandbox mode.
    pub read_only: bool,
    /// Saved custom model overrides (`[models.<id>]`) from global `config.toml`.
    pub custom_models: BTreeMap<String, CustomModelConfig>,
    /// Effective runtime defaults, guardrails, and `[resume]` preferences.
    pub runtime: RuntimePrefsView,
    /// Discovered Agent Skills for the active workspace.
    pub skills: Vec<SkillSummary>,
    /// Discovered memory/instruction files for the active workspace.
    pub memory_files: Vec<MemoryFileSummary>,
    /// Whether project-level `.medal.toml` is currently trusted and loaded.
    pub trust_project_config: bool,
    /// Whether a `<workspace>/.medal.toml` file exists on disk.
    pub has_project_config: bool,
    /// Number of models currently loaded in the active catalog.
    pub catalog_model_count: usize,
}

/// Change category for a working-tree file entry in [`GitOverviewView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitFileChangeKind {
    /// Modified tracked file.
    Modified,
    /// Newly added / staged file.
    Added,
    /// Deleted tracked file.
    Deleted,
    /// Renamed file.
    Renamed,
    /// Copied file.
    Copied,
    /// Unmerged conflict entry.
    Unmerged,
    /// Untracked working-tree file.
    Untracked,
}

/// Single staged, unstaged, or untracked file in the workspace Git status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileEntry {
    /// Workspace-relative file path.
    pub path: String,
    /// Two-character porcelain status indicator (e.g. `"M "`, `" M"`, `"??"`).
    pub code: String,
    /// High-level change category.
    pub kind: GitFileChangeKind,
    /// `true` when this entry represents a staged index change.
    pub staged: bool,
    /// `true` when this entry represents an untracked file.
    pub untracked: bool,
}

/// Alias for [`GitFileEntry`] matching audit specification terminology.
pub type GitFileStatus = GitFileEntry;

/// Summary of a recent Git commit shown in the Git inspector tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommitEntry {
    /// Full 40-character commit SHA.
    pub sha: String,
    /// Abbreviated commit SHA.
    pub short_sha: String,
    /// Single-line commit subject.
    pub subject: String,
    /// Author display name.
    pub author: String,
    /// Human-readable relative commit timestamp (e.g. `"2 hours ago"`).
    pub relative_time: String,
}

/// Alias for [`GitCommitEntry`] matching audit specification terminology.
pub type GitCommitSummary = GitCommitEntry;

/// Summary of the current branch's GitHub pull request returned by `gh pr view --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestView {
    /// GitHub pull request number.
    pub number: u64,
    /// Pull request title.
    pub title: String,
    /// Lifecycle state (e.g. `"OPEN"`, `"MERGED"`, `"CLOSED"`).
    pub state: String,
    /// Web URL for the pull request.
    pub url: String,
    /// Head branch name.
    pub head_ref: String,
    /// Target base branch name.
    pub base_ref: String,
    /// Whether the pull request is marked as draft.
    pub is_draft: bool,
    /// Review decision (e.g. `"APPROVED"`, `"CHANGES_REQUESTED"`, `"REVIEW_REQUIRED"`).
    pub review_decision: Option<String>,
    /// Number of passing status checks.
    pub checks_passed: usize,
    /// Number of failing status checks.
    pub checks_failed: usize,
    /// Number of in-progress or pending status checks.
    pub checks_pending: usize,
}

/// GitHub CLI (`gh`) availability and PR state for the active branch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GhPrState {
    /// Local repository is ready and the optional GitHub lookup is in progress.
    Loading,
    /// `gh` is installed, authenticated, and returned a PR for the current branch.
    Ready(PullRequestView),
    /// `gh` binary was not found on `PATH`.
    NotInstalled,
    /// `gh` is installed but requires `gh auth login`.
    NotAuthenticated,
    /// `gh` is available, and no PR exists yet for the active branch.
    #[default]
    NoPr,
    /// Non-fatal `gh` CLI error (offline, non-GitHub remote, or timeout).
    Error(String),
}

/// Alias for [`GhPrState`] matching audit specification terminology.
pub type GhAvailability = GhPrState;

/// Snapshot of local Git repository state, recent commits, and GitHub PR status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitOverviewView {
    /// Whether the active workspace resides inside a Git repository.
    pub is_git_repo: bool,
    /// Local branches, most recently committed first.
    pub branches: Vec<String>,
    /// Active branch name (or detached HEAD label).
    pub branch: Option<String>,
    /// Upstream tracking branch name, if configured.
    pub upstream: Option<String>,
    /// Commits ahead of upstream.
    pub ahead: usize,
    /// Commits behind upstream.
    pub behind: usize,
    /// Staged, unstaged, and untracked files in the working tree.
    pub files: Vec<GitFileEntry>,
    /// Up to 20 most recent commits on `HEAD`.
    pub commits: Vec<GitCommitEntry>,
    /// Associated GitHub PR availability and status.
    pub pr_state: GhPrState,
}

impl GitOverviewView {
    /// Infer a likely default base branch from the local branch list (`"main"` then `"master"`).
    pub fn infer_default_base_branch(&self) -> Option<&str> {
        ["main", "master"]
            .into_iter()
            .find(|&candidate| self.branches.iter().any(|b| b == candidate))
    }
}

/// Coalesced tool-call argument streaming delta chunk for a single tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallDeltaChunk {
    /// Protocol tool call identifier.
    pub call_id: ToolCallId,
    /// Registered tool name, when present on the initial or early delta.
    pub name: Option<String>,
    /// Coalesced raw JSON argument delta fragment.
    pub args_delta: String,
}

/// Coalesced live progress output update for a running tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProgressChunk {
    /// Protocol tool call identifier.
    pub call_id: ToolCallId,
    /// Bounded coalesced progress lines joined by `\n`.
    pub message: String,
}

/// Target diff scope for an AI code review launched from the Git inspector tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewScope {
    /// All uncommitted staged, unstaged, and untracked workspace changes.
    Uncommitted,
    /// Diff comparing `HEAD` against a base branch or Git ref.
    BaseBranch(String),
    /// Single commit SHA or ref (e.g. `"HEAD"`).
    Commit(String),
}

impl ReviewScope {
    /// Short human-readable label describing the review scope.
    pub fn display_label(&self) -> String {
        match self {
            Self::Uncommitted => "uncommitted changes".to_owned(),
            Self::BaseBranch(base) => format!("changes vs {base}"),
            Self::Commit(sha) => format!("commit {sha}"),
        }
    }
}

/// View projection of a session background shell job managed by [`medal_tools::BackgroundShellManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgJobView {
    /// Unique job identifier (e.g. `"bg_1"`).
    pub id: String,
    /// Original shell command string.
    pub command: String,
    /// Workspace-relative working directory.
    pub cwd: String,
    /// Human-readable status label (e.g. `"running"`, `"exited(0)"`, `"stopped"`).
    pub status: String,
    /// Whether the job is still running.
    pub running: bool,
    /// Elapsed runtime in milliseconds (frozen once completed).
    pub elapsed_ms: u64,
}

impl From<BackgroundJobSummary> for BgJobView {
    fn from(summary: BackgroundJobSummary) -> Self {
        Self {
            id: summary.id,
            command: summary.command,
            cwd: summary.cwd,
            status: summary.status,
            running: summary.running,
            elapsed_ms: summary.elapsed_ms,
        }
    }
}

/// Form draft for creating or editing a delegated approver profile in Settings -> Approver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApproverProfileDraft {
    /// Universal CLI reviewer (`type = "cli"`).
    Cli {
        /// Profile name under `[approval.providers.<name>]`.
        name: String,
        /// Executable name or absolute path.
        command: PathBuf,
        /// CLI arguments (may include `{system_prompt}` or `{system_prompt_toml}`).
        args: Vec<String>,
        /// Extra environment variable names to pass through.
        pass_env: Vec<String>,
        /// Optional path to extra reviewer instructions.
        instructions_file: Option<PathBuf>,
    },
    /// Medal model reviewer (`type = "agent"`).
    Agent {
        /// Profile name under `[approval.providers.<name>]`.
        name: String,
        /// Provider ID (e.g. `"anthropic"`, `"openai"`).
        provider: String,
        /// Model ID.
        model: String,
        /// Optional path to extra reviewer instructions.
        instructions_file: Option<PathBuf>,
    },
    /// Raw JSON stdin/stdout command hook (`type = "command"`).
    Command {
        /// Profile name under `[approval.providers.<name>]`.
        name: String,
        /// Absolute executable path.
        command: PathBuf,
        /// Command arguments.
        args: Vec<String>,
        /// Extra environment variable names to pass through.
        pass_env: Vec<String>,
    },
}

impl ApproverProfileDraft {
    /// Borrow the profile name.
    pub fn name(&self) -> &str {
        match self {
            Self::Cli { name, .. } | Self::Agent { name, .. } | Self::Command { name, .. } => name,
        }
    }

    /// Convert this form draft into a `(name, Reviewer)` pair suitable for [`ApprovalConfig::providers`].
    pub fn into_reviewer(self) -> (String, Reviewer) {
        match self {
            Self::Cli {
                name,
                command,
                args,
                pass_env,
                instructions_file,
            } => (
                name,
                Reviewer::Cli {
                    command,
                    args,
                    pass_env,
                    instructions_file,
                },
            ),
            Self::Agent {
                name,
                provider,
                model,
                instructions_file,
            } => (
                name,
                Reviewer::Agent {
                    provider,
                    model,
                    instructions_file,
                },
            ),
            Self::Command {
                name,
                command,
                args,
                pass_env,
            } => (
                name,
                Reviewer::Command {
                    command,
                    args,
                    pass_env,
                },
            ),
        }
    }
}

/// Commands dispatched from GPUI views to a tab's background `SessionBridge` actor.
#[derive(Clone)]
pub enum UiCommand {
    /// Start a new user turn with text and optional staged attachments.
    Prompt {
        /// Prompt text entered by the user.
        text: String,
        /// Staged file or clipboard image attachments.
        attachments: Vec<AttachmentDraft>,
    },
    /// Queue a mid-turn steering message while the current turn is running.
    Steer {
        /// Steering text entered by the user.
        text: String,
        /// Staged file or clipboard image attachments.
        attachments: Vec<AttachmentDraft>,
    },
    /// Gracefully cancel the currently running turn.
    Cancel,
    /// Reply to a pending tool approval request.
    ApproveTool {
        /// Call ID from [`AgentEvent::ApprovalRequested`].
        call_id: ToolCallId,
        /// Operator approval decision.
        decision: ApprovalDecision,
    },
    /// Reply to a pending `ask_user` question request.
    AnswerQuestion {
        /// Call ID from [`AgentEvent::UserQuestionRequested`].
        call_id: ToolCallId,
        /// Selected options / freeform text / cancellation flag.
        response: UserQuestionResponse,
    },
    /// Switch the session's policy mode (`Standard`, `Plan`, `AutoEdit`, `BypassApprovals`, `Yolo`).
    SetPolicyMode {
        /// Target policy mode.
        mode: PolicyMode,
    },
    /// Update extended thinking / reasoning configuration.
    SetThinking {
        /// Target thinking configuration.
        thinking: ThinkingConfig,
    },
    /// Hot-switch the active model (`model_id` or `provider/model_id`).
    SwitchModel {
        /// Model selector string.
        model: String,
    },
    /// Trigger manual context compaction on the active branch.
    Compact {
        /// Optional focus instructions for the compactor.
        instructions: Option<String>,
    },
    /// Rename the current session title.
    RenameSession {
        /// New display title.
        title: String,
    },
    /// Switch the tab's active session (`None` creates a fresh deferred session).
    SwitchSession {
        /// Session ID to resume, or `None` to start a new session.
        target: Option<SessionId>,
    },
    /// Fork the active branch to a historical DAG entry.
    Fork {
        /// Target historical entry ID.
        target: EntryId,
    },
    /// Refresh tracked workspace file changes starting from a 1-based user turn.
    RefreshChanges {
        /// Inclusive starting turn number (`>= 1`).
        from_turn: usize,
    },
    /// Load a unified diff preview for a single 1-based change row.
    PreviewChangeDiff {
        /// Inclusive starting turn number (`>= 1`).
        from_turn: usize,
        /// 1-based index of the change row.
        index: usize,
    },
    /// Load a unified diff preview tagged with a caller `request_id` for stale-response rejection.
    PreviewChangeDiffWithId {
        /// Monotonic caller request identifier.
        request_id: u64,
        /// Inclusive starting turn number (`>= 1`).
        from_turn: usize,
        /// 1-based index of the change row.
        index: usize,
    },
    /// Restore a single tracked file (`Some(index)`) or all tracked files (`None`).
    RestoreChange {
        /// Inclusive starting turn number (`>= 1`).
        from_turn: usize,
        /// Optional 1-based row index; `None` restores all tracked files in range.
        index: Option<usize>,
        /// Expected workspace-relative path confirmed by the user (guards against index shift).
        expected_path: Option<PathBuf>,
    },
    /// Rewind the conversation to `point`, optionally restoring workspace files atomically.
    Rewind {
        /// Target rewind anchor on the active branch.
        point: RewindPoint,
        /// Whether to also restore tracked workspace files from `point.turn_index`.
        restore_files: bool,
    },
    /// Clear an interrupted file-restore recovery checkpoint without modifying files or chat.
    ForgetRestore,
    /// Query fresh [`SessionStatus`] (context breakdown, cumulative usage, todos).
    RefreshStatus,
    /// Query fresh [`RewindPoint`] entries for inline chat rewind actions.
    RefreshRewindPoints,
    /// Query fresh catalog model choices, saved credential summaries, and permission rules.
    RefreshCatalog,
    /// Clear all `ApproveForSession` / `ApprovePatternForSession` grants for this session.
    ClearSessionApprovals,
    /// Hot-reload global/project config and credentials from disk.
    ReloadConfig {
        /// Optional project trust override.
        trust_project: Option<bool>,
    },
    /// Persist or update a provider's credentials and refresh the runtime provider.
    SaveProviderAuth {
        /// Credential update payload.
        update: ProviderAuthUpdate,
    },
    /// Remove a saved provider credential.
    RemoveProviderAuth {
        /// Provider identifier to remove.
        provider_id: String,
    },
    /// Probe connectivity and credentials against a provider endpoint without saving yet.
    ProbeProvider {
        /// Provider identifier (e.g. `"anthropic"`, `"openai"`, `"custom"`).
        provider_id: String,
        /// Optional custom base URL.
        base_url: Option<String>,
        /// Optional API key (redacted in `Debug` output).
        api_key: Option<String>,
        /// Optional wire protocol override.
        protocol: Option<WireProtocol>,
    },
    /// Append a persistent permission rule to config and reload the policy engine.
    AddPermissionRule {
        /// Rule to add.
        rule: PolicyRule,
    },
    /// Remove a permission rule by ID or 1-based index selector.
    RemovePermissionRule {
        /// Rule ID or 1-based index string.
        selector: String,
    },
    /// Apply a live OS sandbox policy update.
    UpdateSandboxPolicy {
        /// Sandbox policy mutation.
        update: SandboxPolicyUpdate,
    },
    /// Request a fresh [`ConfigSnapshot`] (approval, sandbox prefs, custom models, skills, memory, runtime).
    RefreshConfig,
    /// Re-discover workspace memory files and Agent Skills and refresh the live system prompt.
    RefreshContext,
    /// Validate, persist, and apply a full `[approval]` configuration live on Core.
    SaveApprovalConfig {
        /// Complete approval configuration to save and apply.
        config: Box<ApprovalConfig>,
    },
    /// Remove a saved approver profile by name (falling back to `"human"` if active).
    RemoveApproverProfile {
        /// Profile name under `[approval.providers]`.
        name: String,
    },
    /// Run a non-destructive synthetic approval dry-run against a saved profile or unsaved CLI draft.
    TestApprover {
        /// Saved profile name or ad-hoc CLI candidate.
        target: Box<ApproverTestTarget>,
    },
    /// Create or update `[models.<id>]` in global config and merge into the active catalog.
    UpsertCustomModel {
        /// Model ID key under `[models.<id>]`.
        id: String,
        /// Optional previous model ID to atomically remove in the same config write on rename.
        previous_id: Option<String>,
        /// Custom model capability and endpoint overrides.
        config: Box<CustomModelConfig>,
    },
    /// Remove `[models.<id>]` from global config and refresh the active catalog.
    RemoveCustomModel {
        /// Model ID key to remove.
        id: String,
    },
    /// Persist top-level default settings (`provider`, `model`, `effort`, `policy_mode`, `cache_ttl`).
    SaveDefaultSettings {
        /// Partial update of default settings.
        patch: Box<DefaultSettingsPatch>,
    },
    /// Fetch the latest `models.dev` catalog, persist it to local cache, and merge onto built-ins.
    SyncModelsDev,
    /// Persist runtime guardrails, discovery toggles, `[resume]`, and `[sandbox_policy]` defaults
    /// and hot-reload configuration.
    SaveRuntimePreferences {
        /// Partial update of runtime preferences.
        patch: Box<RuntimePreferencesPatch>,
    },
    /// Refresh Git branch, working-tree status, recent commits, and `gh pr` status for the workspace.
    RefreshGitOverview,
    /// Force-refresh Git overview and bypass the `gh pr view` TTL / negative cache.
    RefreshGitOverviewForce,
    /// Switch to a local branch, optionally creating it from HEAD.
    SwitchGitBranch {
        /// Local branch name.
        name: String,
        /// Create a new branch without overwriting existing refs.
        create: bool,
    },
    /// Load a unified diff for a single workspace-relative Git file.
    LoadGitFileDiff {
        /// Workspace-relative file path.
        path: String,
        /// `true` to diff staged index changes; `false` for working-tree or untracked preview.
        staged: bool,
    },
    /// Load a unified diff for a Git file tagged with a caller `request_id`.
    LoadGitFileDiffWithId {
        /// Monotonic caller request identifier.
        request_id: u64,
        /// Workspace-relative file path.
        path: String,
        /// `true` to diff staged index changes; `false` for working-tree or untracked preview.
        staged: bool,
    },
    /// Load `git show --stat --patch` for a commit SHA or ref.
    LoadGitCommitDiff {
        /// Commit SHA or Git ref.
        sha: String,
    },
    /// Load `git show --stat --patch` for a commit tagged with a caller `request_id`.
    LoadGitCommitDiffWithId {
        /// Monotonic caller request identifier.
        request_id: u64,
        /// Commit SHA or Git ref.
        sha: String,
    },
    /// Load `git diff --stat --patch <base_ref>...HEAD` for branch/PR diff inspection.
    LoadGitBranchDiff {
        /// Monotonic caller request identifier.
        request_id: u64,
        /// Target base branch or Git ref.
        base_ref: String,
    },
    /// Stage a single workspace-relative path (`git add -- <path>`).
    GitStageFile {
        /// Workspace-relative file path.
        path: String,
    },
    /// Unstage a single workspace-relative path (`git restore --staged -- <path>`).
    GitUnstageFile {
        /// Workspace-relative file path.
        path: String,
    },
    /// Stage all working-tree and untracked changes (`git add -A`).
    GitStageAll,
    /// Unstage all staged index changes.
    GitUnstageAll,
    /// Discard unstaged working-tree edits or remove an untracked file.
    GitDiscardFile {
        /// Workspace-relative file path.
        path: String,
    },
    /// Create a local Git commit with the staged changes.
    GitCommit {
        /// Non-empty commit message.
        message: String,
    },
    /// Push the current branch to its upstream remote (setting upstream on `origin` if absent).
    GitPush,
    /// Create a GitHub pull request for the current branch via `gh pr create`.
    CreateGitHubPr {
        /// Pull request title.
        title: String,
        /// Pull request description body.
        body: String,
        /// Optional target base branch.
        base: Option<String>,
        /// Whether to create as a draft PR.
        draft: bool,
    },
    /// Build a Git code-review prompt for `scope` and submit it to the active chat session.
    RunCodeReview {
        /// Git diff scope to review.
        scope: ReviewScope,
        /// Optional extra review focus instructions.
        instructions: Option<String>,
    },
    /// Build and submit a Git code-review prompt tagged with a caller `request_seq`.
    RunCodeReviewWithSeq {
        /// Git diff scope to review.
        scope: ReviewScope,
        /// Optional extra review focus instructions.
        instructions: Option<String>,
        /// Monotonic caller review request sequence number.
        request_seq: u64,
    },
    /// Build and submit an AI code review for a specific commit SHA with optional focus instructions.
    ReviewCommit {
        /// Target commit SHA or ref.
        sha: String,
        /// Optional extra review focus instructions.
        instructions: Option<String>,
        /// Monotonic caller review request sequence number.
        request_seq: u64,
    },
    /// Refresh the list of session background shell jobs (`BackgroundShellManager`).
    RefreshBgJobs,
    /// Peek bounded trailing `(stdout, stderr)` of a background job without advancing poll cursors.
    PeekBgJob {
        /// Background job ID (e.g. `"bg_1"`).
        job_id: String,
        /// Maximum trailing bytes to read per stream.
        max_bytes: usize,
    },
    /// Terminate a running background shell job cleanly.
    StopBgJob {
        /// Background job ID (e.g. `"bg_1"`).
        job_id: String,
    },
    /// Gracefully shut down the underlying `Client` and release session write locks.
    Shutdown,
}

impl fmt::Debug for UiCommand {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prompt { text, attachments } => f
                .debug_struct("Prompt")
                .field("text_len", &text.len())
                .field("attachments", attachments)
                .finish(),
            Self::Steer { text, attachments } => f
                .debug_struct("Steer")
                .field("text_len", &text.len())
                .field("attachments", attachments)
                .finish(),
            Self::Cancel => f.write_str("Cancel"),
            Self::ApproveTool { call_id, decision } => f
                .debug_struct("ApproveTool")
                .field("call_id", call_id)
                .field("decision", decision)
                .finish(),
            Self::AnswerQuestion { call_id, response } => f
                .debug_struct("AnswerQuestion")
                .field("call_id", call_id)
                .field("response", response)
                .finish(),
            Self::SetPolicyMode { mode } => {
                f.debug_struct("SetPolicyMode").field("mode", mode).finish()
            }
            Self::SetThinking { thinking } => f
                .debug_struct("SetThinking")
                .field("thinking", thinking)
                .finish(),
            Self::SwitchModel { model } => {
                f.debug_struct("SwitchModel").field("model", model).finish()
            }
            Self::Compact { instructions } => f
                .debug_struct("Compact")
                .field("has_instructions", &instructions.is_some())
                .finish(),
            Self::RenameSession { title } => f
                .debug_struct("RenameSession")
                .field("title", title)
                .finish(),
            Self::SwitchSession { target } => f
                .debug_struct("SwitchSession")
                .field("target", target)
                .finish(),
            Self::Fork { target } => f.debug_struct("Fork").field("target", target).finish(),
            Self::RefreshChanges { from_turn } => f
                .debug_struct("RefreshChanges")
                .field("from_turn", from_turn)
                .finish(),
            Self::PreviewChangeDiff { from_turn, index } => f
                .debug_struct("PreviewChangeDiff")
                .field("from_turn", from_turn)
                .field("index", index)
                .finish(),
            Self::PreviewChangeDiffWithId {
                request_id,
                from_turn,
                index,
            } => f
                .debug_struct("PreviewChangeDiffWithId")
                .field("request_id", request_id)
                .field("from_turn", from_turn)
                .field("index", index)
                .finish(),
            Self::RestoreChange {
                from_turn,
                index,
                expected_path,
            } => f
                .debug_struct("RestoreChange")
                .field("from_turn", from_turn)
                .field("index", index)
                .field("expected_path", expected_path)
                .finish(),
            Self::Rewind {
                point,
                restore_files,
            } => f
                .debug_struct("Rewind")
                .field("turn_index", &point.turn_index)
                .field("restore_files", restore_files)
                .finish(),
            Self::ForgetRestore => f.write_str("ForgetRestore"),
            Self::RefreshStatus => f.write_str("RefreshStatus"),
            Self::RefreshRewindPoints => f.write_str("RefreshRewindPoints"),
            Self::RefreshCatalog => f.write_str("RefreshCatalog"),
            Self::ClearSessionApprovals => f.write_str("ClearSessionApprovals"),
            Self::ReloadConfig { trust_project } => f
                .debug_struct("ReloadConfig")
                .field("trust_project", trust_project)
                .finish(),
            Self::SaveProviderAuth { update } => f
                .debug_struct("SaveProviderAuth")
                .field("update", update)
                .finish(),
            Self::RemoveProviderAuth { provider_id } => f
                .debug_struct("RemoveProviderAuth")
                .field("provider_id", provider_id)
                .finish(),
            Self::ProbeProvider {
                provider_id,
                base_url,
                api_key,
                protocol,
            } => f
                .debug_struct("ProbeProvider")
                .field("provider_id", provider_id)
                .field("base_url", base_url)
                .field("api_key", &api_key.as_ref().map(|_| "[REDACTED]"))
                .field("protocol", protocol)
                .finish(),
            Self::AddPermissionRule { rule } => f
                .debug_struct("AddPermissionRule")
                .field("rule", rule)
                .finish(),
            Self::RemovePermissionRule { selector } => f
                .debug_struct("RemovePermissionRule")
                .field("selector", selector)
                .finish(),
            Self::UpdateSandboxPolicy { update } => f
                .debug_struct("UpdateSandboxPolicy")
                .field("update", update)
                .finish(),
            Self::RefreshConfig => f.write_str("RefreshConfig"),
            Self::RefreshContext => f.write_str("RefreshContext"),
            Self::SaveApprovalConfig { config } => f
                .debug_struct("SaveApprovalConfig")
                .field("provider", &config.provider)
                .field("timeout_secs", &config.timeout_secs)
                .field("profile_count", &config.providers.len())
                .finish(),
            Self::RemoveApproverProfile { name } => f
                .debug_struct("RemoveApproverProfile")
                .field("name", name)
                .finish(),
            Self::TestApprover { target } => f
                .debug_struct("TestApprover")
                .field("target", target)
                .finish(),
            Self::UpsertCustomModel {
                id,
                previous_id,
                config,
            } => f
                .debug_struct("UpsertCustomModel")
                .field("id", id)
                .field("previous_id", previous_id)
                .field("config", config)
                .finish(),
            Self::RemoveCustomModel { id } => {
                f.debug_struct("RemoveCustomModel").field("id", id).finish()
            }
            Self::SaveDefaultSettings { patch } => f
                .debug_struct("SaveDefaultSettings")
                .field("patch", patch)
                .finish(),
            Self::SyncModelsDev => f.write_str("SyncModelsDev"),
            Self::SaveRuntimePreferences { patch } => f
                .debug_struct("SaveRuntimePreferences")
                .field("patch", patch)
                .finish(),
            Self::SwitchGitBranch { name, create } => f
                .debug_struct("SwitchGitBranch")
                .field("name", name)
                .field("create", create)
                .finish(),
            Self::RefreshGitOverview => f.write_str("RefreshGitOverview"),
            Self::RefreshGitOverviewForce => f.write_str("RefreshGitOverviewForce"),
            Self::LoadGitFileDiff { path, staged } => f
                .debug_struct("LoadGitFileDiff")
                .field("path", path)
                .field("staged", staged)
                .finish(),
            Self::LoadGitFileDiffWithId {
                request_id,
                path,
                staged,
            } => f
                .debug_struct("LoadGitFileDiffWithId")
                .field("request_id", request_id)
                .field("path", path)
                .field("staged", staged)
                .finish(),
            Self::LoadGitCommitDiff { sha } => f
                .debug_struct("LoadGitCommitDiff")
                .field("sha", sha)
                .finish(),
            Self::LoadGitCommitDiffWithId { request_id, sha } => f
                .debug_struct("LoadGitCommitDiffWithId")
                .field("request_id", request_id)
                .field("sha", sha)
                .finish(),
            Self::LoadGitBranchDiff {
                request_id,
                base_ref,
            } => f
                .debug_struct("LoadGitBranchDiff")
                .field("request_id", request_id)
                .field("base_ref", base_ref)
                .finish(),
            Self::GitStageFile { path } => {
                f.debug_struct("GitStageFile").field("path", path).finish()
            }
            Self::GitUnstageFile { path } => f
                .debug_struct("GitUnstageFile")
                .field("path", path)
                .finish(),
            Self::GitStageAll => f.write_str("GitStageAll"),
            Self::GitUnstageAll => f.write_str("GitUnstageAll"),
            Self::GitDiscardFile { path } => f
                .debug_struct("GitDiscardFile")
                .field("path", path)
                .finish(),
            Self::GitCommit { message } => f
                .debug_struct("GitCommit")
                .field("message_len", &message.len())
                .finish(),
            Self::GitPush => f.write_str("GitPush"),
            Self::CreateGitHubPr {
                title, base, draft, ..
            } => f
                .debug_struct("CreateGitHubPr")
                .field("title", title)
                .field("base", base)
                .field("draft", draft)
                .finish(),
            Self::RunCodeReview {
                scope,
                instructions,
            } => f
                .debug_struct("RunCodeReview")
                .field("scope", scope)
                .field("has_instructions", &instructions.is_some())
                .finish(),
            Self::RunCodeReviewWithSeq {
                scope,
                instructions,
                request_seq,
            } => f
                .debug_struct("RunCodeReviewWithSeq")
                .field("scope", scope)
                .field("has_instructions", &instructions.is_some())
                .field("request_seq", request_seq)
                .finish(),
            Self::ReviewCommit {
                sha,
                instructions,
                request_seq,
            } => f
                .debug_struct("ReviewCommit")
                .field("sha", sha)
                .field("has_instructions", &instructions.is_some())
                .field("request_seq", request_seq)
                .finish(),
            Self::RefreshBgJobs => f.write_str("RefreshBgJobs"),
            Self::PeekBgJob { job_id, max_bytes } => f
                .debug_struct("PeekBgJob")
                .field("job_id", job_id)
                .field("max_bytes", max_bytes)
                .finish(),
            Self::StopBgJob { job_id } => {
                f.debug_struct("StopBgJob").field("job_id", job_id).finish()
            }
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

/// Events pushed from a background `SessionBridge` actor to the GPUI UI thread.
#[derive(Debug, Clone)]
pub enum BridgeEvent {
    /// Initial or switched session metadata and active-branch history entries.
    SessionOpened {
        /// Opened session ID.
        session_id: SessionId,
        /// Canonical workspace root directory.
        workspace_root: PathBuf,
        /// Active Git branch name, if the workspace is a Git repository.
        git_branch: Option<String>,
        /// Active model identifier.
        model_id: String,
        /// Active provider identifier.
        provider_id: String,
        /// Effective policy mode.
        policy_mode: PolicyMode,
        /// Effective thinking configuration.
        thinking: ThinkingConfig,
        /// Whether OS process sandboxing is currently enabled.
        sandbox_enabled: bool,
        /// Whether the active provider has usable credentials (false triggers onboarding).
        provider_ready: bool,
        /// Active-branch DAG entries used to hydrate the transcript view.
        entries: Vec<SessionEntry>,
        /// Optional pricing table for live cost estimates.
        pricing: Option<ModelPricing>,
        /// Non-fatal startup warnings surfaced to the user.
        warnings: Vec<String>,
    },
    /// Coalesced (~16ms) streaming text and thinking deltas to avoid per-token GPUI redraws.
    StreamBatch {
        /// Active turn identifier.
        turn_id: TurnId,
        /// Accumulated assistant markdown text delta.
        text_delta: String,
        /// Accumulated assistant reasoning/thinking delta.
        thinking_delta: String,
    },
    /// Coalesced (~16ms) streaming tool-call argument deltas.
    ToolCallDeltaBatch {
        /// Active turn identifier.
        turn_id: TurnId,
        /// Coalesced per-call argument delta chunks.
        deltas: Vec<ToolCallDeltaChunk>,
    },
    /// Coalesced (~16ms) live progress lines for running tool invocations.
    ToolProgressBatch {
        /// Coalesced per-call progress chunks.
        updates: Vec<ToolProgressChunk>,
    },
    /// Raw protocol [`AgentEvent`] forwarded verbatim at semantic boundaries.
    Agent(AgentEvent),
    /// Emitted immediately when a manual context compaction task begins executing.
    CompactionStarted,
    /// Emitted when an async manual compaction task finishes (`Ok(())` or `Err(diagnostic)`).
    CompactionFinished(Result<(), String>),
    /// Fresh [`SessionStatus`] snapshot (context breakdown, cumulative usage, todos).
    StatusUpdated(SessionStatus),
    /// Fresh catalog model options, sanitized saved credentials, and configured permission rules.
    CatalogUpdated {
        /// Available models for the picker.
        models: Vec<CatalogModelChoice>,
        /// Saved credential summaries for settings/auth views.
        configured_providers: Vec<ProviderAuthSummary>,
        /// Configured static permission rules.
        permission_rules: Vec<PolicyRule>,
    },
    /// Tracked workspace file changes summary for the Changes inspector tab.
    ChangesUpdated {
        /// Inclusive starting turn used for the query.
        from_turn: usize,
        /// Summary rows and recovery flags.
        summary: ChangesSummaryView,
    },
    /// Unified diff text loaded for a single tracked workspace file.
    ChangeDiffLoaded {
        /// Display path of the inspected file.
        path: String,
        /// Unified diff payload.
        diff_text: String,
    },
    /// Request-tagged result of loading a tracked workspace file diff (supports error display &
    /// stale-response rejection).
    ChangeDiffResult {
        /// Caller request ID (`0` for untagged legacy requests).
        request_id: u64,
        /// Display path of the inspected file.
        path: String,
        /// Unified diff text on success, or user-facing error diagnostic.
        result: Result<String, String>,
    },
    /// Updated list of active-branch rewind anchors for inline chat rewind actions.
    RewindPointsUpdated(Vec<RewindPoint>),
    /// Emitted after a rewind succeeds so the composer can prefill the rewound prompt text.
    RewindCompleted {
        /// Original raw user input from the rewound turn, if available.
        prefill_input: Option<String>,
        /// Number of workspace files restored during the rewind.
        restored_files: usize,
    },
    /// Result of saving or removing provider credentials.
    AuthSaved {
        /// Human-readable status summary.
        message: String,
        /// Whether the active provider is now ready to serve turns.
        provider_ready: bool,
    },
    /// Result of a live provider connection probe (`Ok(summary)` or `Err(diagnostic)`).
    ProbeFinished(Result<String, String>),
    /// Live configuration snapshot for Settings (Approver, Sandbox, Custom Models, Skills, Memory, Runtime).
    ConfigSnapshot(Box<ConfigSnapshot>),
    /// Result of a delegated approver dry-run test (`Ok(report)` or `Err(diagnostic)`).
    ApproverTestFinished(Result<String, String>),
    /// Result of syncing the `models.dev` catalog (`Ok(total_models)` or `Err(diagnostic)`).
    ModelsDevSynced(Result<usize, String>),
    /// Fresh workspace Git overview (branch, files, commits, and GitHub PR state).
    GitOverviewUpdated(GitOverviewView),
    /// Detected default base branch (from `origin/HEAD` or local `main`/`master`).
    GitBaseBranchDetected(Option<String>),
    /// Pull request status arriving after the local snapshot.
    GitPrUpdated(GhPrState),
    /// Updated local snapshot after switching branches, or Git's diagnostic.
    GitBranchFinished(Result<GitOverviewView, String>),
    /// Result of a working-tree Git action (stage, unstage, discard, commit, push).
    GitActionFinished {
        /// Short human-readable action label (e.g. `"stage"`, `"commit"`, `"push"`).
        action: String,
        /// Fresh local Git overview on success, or Git diagnostic on failure.
        result: Result<GitOverviewView, String>,
    },
    /// Loaded unified diff for a Git working-tree file or commit.
    GitDiffLoaded {
        /// Display heading (file path or commit SHA).
        title: String,
        /// Unified diff payload.
        diff_text: String,
    },
    /// Request-tagged result of loading a Git file, commit, or branch diff.
    GitDiffResult {
        /// Caller request ID (`0` for untagged legacy requests).
        request_id: u64,
        /// Display heading (file path, commit SHA, or branch range).
        title: String,
        /// `Some(true)` for staged index diff, `Some(false)` for unstaged/untracked, `None` for commit/branch.
        staged: Option<bool>,
        /// Unified diff payload on success, or user-facing error diagnostic.
        result: Result<String, String>,
    },
    /// Result of creating a GitHub pull request (`Ok(pr_url)` or `Err(diagnostic)`).
    PrCreated(Result<String, String>),
    /// Emitted when `UiCommand::RunCodeReview` submits a review prompt into the chat session.
    CodeReviewSubmitted {
        /// Concise user-facing summary label (e.g. `"Code review: uncommitted changes"`).
        label: String,
    },
    /// Emitted when preparing or submitting a code review fails (unblocks review button reliably).
    CodeReviewFailed {
        /// Caller review request sequence number (`0` for untagged legacy requests).
        request_seq: u64,
        /// User-facing diagnostic message.
        error: String,
    },
    /// Refreshed list of session background shell jobs.
    BgJobsUpdated(Vec<BgJobView>),
    /// Bounded trailing `(stdout, stderr)` peeked for a single background shell job.
    BgJobOutputLoaded {
        /// Target background job ID.
        job_id: String,
        /// Trailing stdout text.
        stdout: String,
        /// Trailing stderr text.
        stderr: String,
    },
    /// Target session is locked by another running Medal process (e.g. CLI `medal -r`).
    SessionBusy {
        /// Conflicting session ID.
        session_id: SessionId,
        /// User-facing diagnostic explaining the lock conflict.
        message: String,
    },
    /// Configuration/settings error surfaced in Settings or Auth modals without adding a
    /// notice pill into the chat transcript.
    ConfigError(String),
    /// General toast / inline status notice emitted by the bridge.
    Notice {
        /// Notice message text.
        text: String,
        /// Whether this notice represents an error condition.
        is_error: bool,
    },
    /// Bridge task terminated cleanly and released all underlying resources.
    BridgeClosed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_provider_debug_redacts_api_key() {
        let cmd = UiCommand::ProbeProvider {
            provider_id: "anthropic".to_owned(),
            base_url: Some("https://api.anthropic.com".to_owned()),
            api_key: Some("sk-ant-super-secret-value".to_owned()),
            protocol: Some(WireProtocol::AnthropicMessages),
        };
        let rendered = format!("{cmd:?}");
        assert!(!rendered.contains("sk-ant-super-secret-value"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn clipboard_image_debug_omits_raw_bytes() {
        let img = ClipboardImageData {
            media_type: "image/png".to_owned(),
            bytes: vec![0x89, 0x50, 0x4E, 0x47],
            suggested_name: "clipboard-1.png".to_owned(),
        };
        let rendered = format!("{img:?}");
        assert!(rendered.contains("byte_len: 4"));
        assert!(AttachmentDraft::ClipboardImage(img).is_image());
    }
}
