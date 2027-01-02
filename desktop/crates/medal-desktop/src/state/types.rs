//! Frozen UI state data structures shared across `state`, `runtime`, and `ui` modules.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use medal_core::RewindPoint;
use medal_protocol::{
    ApprovalOptions, CapabilityKind, EntryId, SessionId, StopReason, TokenUsage, ToolCallId,
    TurnId, UserQuestionRequest,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::runtime::protocol::{
    ApproverProfileDraft, ApproverTestTarget, BgJobView, ConfigSnapshot, DefaultSettingsPatch,
    GhAvailability, GhPrState, GitCommitEntry, GitCommitSummary, GitFileChangeKind, GitFileEntry,
    GitFileStatus, GitOverviewView, MemoryFileSummary, PullRequestView, ReviewScope,
    RuntimePreferencesPatch, RuntimePrefsView, SkillSummary, TabStatus, ToolCallDeltaChunk,
    ToolProgressChunk,
};
use crate::theme::metrics;

/// Per-domain monotonic revision counters on [`crate::state::reducer::SessionModel`].
///
/// GPUI views observing `Entity<SessionViewModel>` compare only the counter(s) relevant to their
/// slice and skip `cx.notify()` on unrelated updates (such as 60Hz streaming chunks), eliminating
/// full-window re-render cascades.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionRevisions {
    /// Committed transcript rows (`SessionModel::items`) or item expansion state changed.
    pub transcript: u64,
    /// Uncommitted streaming text/thinking/tool-arg draft changed.
    pub streaming: u64,
    /// Window/titlebar metadata (title, branch, model, policy mode, status, badges) changed.
    pub header: u64,
    /// Sidebar session metadata (title, status, attention, busy error, provider readiness) changed.
    pub sidebar_meta: u64,
    /// Composer-relevant state (busy, policy mode, thinking, attachments, prefill, compacting) changed.
    pub composer: u64,
    /// Pending tool approval card or approval queue changed.
    pub approval: u64,
    /// Pending `ask_user` question card or question queue changed.
    pub question: u64,
    /// Tracked workspace changes list, selection, or change diff preview changed.
    pub changes: u64,
    /// Git overview, branch state, PR state, Git actions, Git diff, or code review state changed.
    pub git: u64,
    /// Context budget, session status, todos, usage, cost, or compaction state changed.
    pub context: u64,
    /// Background shell jobs list or peeked background job output changed.
    pub terminal: u64,
    /// Live `ConfigSnapshot`, catalog models, auth summaries, or permission rules changed.
    pub config: u64,
    /// Modal-relevant state (catalog, auth save/probe, approver test, models.dev sync, config) changed.
    pub modals: u64,
}

impl SessionRevisions {
    /// Increment every revision counter (used on full session open/reset).
    pub fn bump_all(&mut self) {
        self.transcript = self.transcript.wrapping_add(1);
        self.streaming = self.streaming.wrapping_add(1);
        self.header = self.header.wrapping_add(1);
        self.sidebar_meta = self.sidebar_meta.wrapping_add(1);
        self.composer = self.composer.wrapping_add(1);
        self.approval = self.approval.wrapping_add(1);
        self.question = self.question.wrapping_add(1);
        self.changes = self.changes.wrapping_add(1);
        self.git = self.git.wrapping_add(1);
        self.context = self.context.wrapping_add(1);
        self.terminal = self.terminal.wrapping_add(1);
        self.config = self.config.wrapping_add(1);
        self.modals = self.modals.wrapping_add(1);
    }

    /// Increment `transcript`.
    pub fn bump_transcript(&mut self) {
        self.transcript = self.transcript.wrapping_add(1);
    }

    /// Increment `streaming`.
    pub fn bump_streaming(&mut self) {
        self.streaming = self.streaming.wrapping_add(1);
    }

    /// Increment `header`.
    pub fn bump_header(&mut self) {
        self.header = self.header.wrapping_add(1);
    }

    /// Increment `sidebar_meta`.
    pub fn bump_sidebar_meta(&mut self) {
        self.sidebar_meta = self.sidebar_meta.wrapping_add(1);
    }

    /// Increment `composer`.
    pub fn bump_composer(&mut self) {
        self.composer = self.composer.wrapping_add(1);
    }

    /// Increment `approval`.
    pub fn bump_approval(&mut self) {
        self.approval = self.approval.wrapping_add(1);
    }

    /// Increment `question`.
    pub fn bump_question(&mut self) {
        self.question = self.question.wrapping_add(1);
    }

    /// Increment `changes`.
    pub fn bump_changes(&mut self) {
        self.changes = self.changes.wrapping_add(1);
    }

    /// Increment `git`.
    pub fn bump_git(&mut self) {
        self.git = self.git.wrapping_add(1);
    }

    /// Increment `context`.
    pub fn bump_context(&mut self) {
        self.context = self.context.wrapping_add(1);
    }

    /// Increment `terminal`.
    pub fn bump_terminal(&mut self) {
        self.terminal = self.terminal.wrapping_add(1);
    }

    /// Increment `config`.
    pub fn bump_config(&mut self) {
        self.config = self.config.wrapping_add(1);
    }

    /// Increment `modals`.
    pub fn bump_modals(&mut self) {
        self.modals = self.modals.wrapping_add(1);
    }
}

/// Lightweight tab/window metadata snapshot extracted from [`crate::state::reducer::SessionModel`]
/// without cloning the transcript, tool outputs, catalog, or diffs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabMetaSnapshot {
    /// Active persisted session ID, if opened.
    pub session_id: Option<SessionId>,
    /// Canonical workspace root directory bound to this session.
    pub workspace_root: PathBuf,
    /// Derived display title for tab/window chrome.
    pub display_title: String,
    /// Explicit or first-prompt session title, if available (`None` for a brand-new untitled chat).
    pub session_title: Option<String>,
    /// Active Git branch name, if detected.
    pub git_branch: Option<String>,
    /// High-level execution / attention indicator.
    pub tab_status: TabStatus,
    /// Number of pending human-in-the-loop approvals and questions.
    pub pending_attention_count: usize,
}

/// Unique identifier for an open workspace tab in the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TabId(pub Uuid);

impl TabId {
    /// Generate a new time-ordered [`TabId`].
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for TabId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Lifecycle state of an individual tool invocation card in the chat transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolStatus {
    /// Model is still streaming JSON arguments for this tool call.
    StreamingArgs,
    /// Tool execution is paused waiting for operator approval.
    PendingApproval,
    /// Tool is actively executing.
    Running,
    /// Tool completed without error.
    Succeeded,
    /// Tool returned an error or was denied.
    Failed,
    /// Tool call was truncated/dropped by the runtime before execution (`ModelToolCallDropped`).
    Dropped,
}

/// Progressive-disclosure view state for a single tool call in the transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCardState {
    /// Stable transcript item ID for virtualized list keying.
    pub item_id: u64,
    /// Protocol tool call identifier.
    pub call_id: ToolCallId,
    /// Owning turn identifier.
    pub turn_id: TurnId,
    /// Registered tool name (e.g. `"read_file"`, `"edit_file"`, `"shell_exec"`).
    pub tool_name: String,
    /// Current lifecycle status.
    pub status: ToolStatus,
    /// Parsed structured JSON arguments, once available.
    pub input: Option<serde_json::Value>,
    /// Incrementally accumulated raw JSON arguments while streaming.
    pub raw_args: String,
    /// Compact 1-line target summary (e.g. file path, glob pattern, or shell command preview).
    pub summary_target: Option<String>,
    /// Latest live progress message emitted via `AgentEvent::ToolProgress`.
    pub progress_message: Option<String>,
    /// Concise single-line result summary shown when collapsed.
    pub output_preview: Option<String>,
    /// Full bounded textual output displayed when expanded.
    pub output: Option<String>,
    /// Extracted unified diff text (if the tool output contains a unified diff).
    pub diff_text: Option<String>,
    /// Number of added lines in `diff_text` for inline `+N` badge display.
    pub added_lines: usize,
    /// Number of removed lines in `diff_text` for inline `-M` badge display.
    pub removed_lines: usize,
    /// Optional disk spill path when output was truncated by the runtime.
    pub spill_path: Option<String>,
    /// Original byte size before truncation, if truncated.
    pub original_output_bytes: Option<usize>,
    /// Whether the user has expanded the card details.
    pub expanded: bool,
    /// Whether the completed result was flagged as an error.
    pub is_error: bool,
}

impl ToolCardState {
    /// Create a placeholder tool card when streaming arguments begin.
    pub fn new_streaming(
        item_id: u64,
        turn_id: TurnId,
        call_id: ToolCallId,
        tool_name: String,
    ) -> Self {
        Self {
            item_id,
            call_id,
            turn_id,
            tool_name,
            status: ToolStatus::StreamingArgs,
            input: None,
            raw_args: String::new(),
            summary_target: None,
            progress_message: None,
            output_preview: None,
            output: None,
            diff_text: None,
            added_lines: 0,
            removed_lines: 0,
            spill_path: None,
            original_output_bytes: None,
            expanded: false,
            is_error: false,
        }
    }

    /// Whether this tool card carries a unified diff payload.
    pub fn has_diff(&self) -> bool {
        self.diff_text.as_deref().is_some_and(|d| !d.is_empty())
    }

    /// Return the primary textual output payload without duplicating diff and output buffers.
    pub fn effective_output(&self) -> Option<&str> {
        self.diff_text
            .as_deref()
            .filter(|d| !d.is_empty())
            .or(self.output.as_deref())
            .or(self.output_preview.as_deref())
    }
}

/// Display chip for an image or document attached to a submitted user message.
#[derive(Clone, PartialEq, Eq)]
pub struct UserAttachmentChip {
    /// Short filename or synthetic label.
    pub label: String,
    /// MIME type string (e.g. `"image/png"`, `"application/pdf"`).
    pub media_type: String,
    /// Approximate byte size for caption display.
    pub byte_len: usize,
    /// Whether this chip represents an image.
    pub is_image: bool,
    /// Optional raw image bytes cached for inline thumbnail rendering.
    pub preview_bytes: Option<Arc<Vec<u8>>>,
}

impl fmt::Debug for UserAttachmentChip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserAttachmentChip")
            .field("label", &self.label)
            .field("media_type", &self.media_type)
            .field("byte_len", &self.byte_len)
            .field("is_image", &self.is_image)
            .field("has_preview", &self.preview_bytes.is_some())
            .finish()
    }
}

/// Flattened render item displayed inside the virtualized [`gpui::ListState`] chat transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopTranscriptItem {
    /// A submitted user message bubble with optional attachment thumbnails/chips.
    UserMessage {
        /// Monotonic transcript item ID.
        id: u64,
        /// Optional persisted DAG entry ID (present after hydration).
        entry_id: Option<EntryId>,
        /// User prompt text.
        text: String,
        /// Attached files or clipboard images.
        attachments: Vec<UserAttachmentChip>,
        /// UTC Unix milliseconds timestamp.
        timestamp_ms: i64,
    },
    /// Collapsible assistant reasoning / thinking block.
    AssistantThinking {
        /// Monotonic transcript item ID.
        id: u64,
        /// Owning turn ID.
        turn_id: TurnId,
        /// Reasoning text (may be empty if `redacted`).
        text: String,
        /// Whether the upstream provider redacted the reasoning body.
        redacted: bool,
        /// Whether the thinking drawer is currently collapsed.
        collapsed: bool,
    },
    /// Assistant prose response rendered as rich Markdown.
    AssistantText {
        /// Monotonic transcript item ID.
        id: u64,
        /// Owning turn ID.
        turn_id: TurnId,
        /// Raw Markdown source text.
        markdown: String,
    },
    /// Progressive-disclosure tool call card.
    ToolCall(Box<ToolCardState>),
    /// Per-turn summary footer displaying duration, token counts, cache hit ratio, and cost.
    TurnFooter {
        /// Monotonic transcript item ID.
        id: u64,
        /// Completed turn ID.
        turn_id: TurnId,
        /// Aggregate token usage reported for this turn.
        usage: TokenUsage,
        /// Final turn stop reason.
        stop_reason: StopReason,
        /// Wall-clock duration in milliseconds, if captured live.
        duration_ms: Option<u64>,
        /// Estimated USD cost computed from model pricing, if available.
        estimated_cost_usd: Option<f64>,
    },
    /// Inline system notification, warning, or recoverable error banner.
    SystemNotice {
        /// Monotonic transcript item ID.
        id: u64,
        /// Human-readable message text.
        text: String,
        /// Whether the notice should use danger/error styling.
        is_error: bool,
    },
    /// Visual divider indicating a persisted context compaction checkpoint.
    CompactionDivider {
        /// Monotonic transcript item ID.
        id: u64,
        /// Persisted checkpoint entry ID.
        checkpoint_id: EntryId,
        /// Estimated token count of the compacted summary.
        estimated_tokens: u64,
        /// Optional short preview of the summary.
        summary_preview: Option<String>,
    },
}

impl DesktopTranscriptItem {
    /// Stable monotonic identifier for list element keying and toggle lookups.
    pub const fn item_id(&self) -> u64 {
        match self {
            Self::UserMessage { id, .. }
            | Self::AssistantThinking { id, .. }
            | Self::AssistantText { id, .. }
            | Self::TurnFooter { id, .. }
            | Self::SystemNotice { id, .. }
            | Self::CompactionDivider { id, .. } => *id,
            Self::ToolCall(card) => card.item_id,
        }
    }
}

/// Uncommitted streaming state for the currently executing model inference step.
///
/// Cleared cleanly when `AgentEvent::StepRetry` or `AgentEvent::ModelStepReset` arrives so
/// transient retries never leave duplicate or corrupted prose in the transcript.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamingDraft {
    /// Active turn ID, if a turn is currently running.
    pub turn_id: Option<TurnId>,
    /// Uncommitted streaming thinking buffer for the current step.
    pub thinking: String,
    /// Uncommitted streaming assistant Markdown text for the current step.
    pub text: String,
    /// Tool calls currently streaming arguments within this step.
    pub active_tools: Vec<ToolCardState>,
    /// Start timestamp of the active turn (UTC Unix milliseconds) for elapsed duration display.
    pub started_at_ms: Option<i64>,
}

impl StreamingDraft {
    /// Whether no streaming text, thinking, or streaming tools are buffered.
    pub fn is_empty(&self) -> bool {
        self.thinking.is_empty() && self.text.is_empty() && self.active_tools.is_empty()
    }

    /// Discard uncommitted buffers from the active inference step while keeping turn identity.
    pub fn clear_step_buffers(&mut self) {
        self.thinking.clear();
        self.text.clear();
        self.active_tools.clear();
    }
}

/// View model for a pending human-in-the-loop tool approval request docked above the composer.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingApprovalView {
    /// Owning turn ID.
    pub turn_id: TurnId,
    /// Tool call ID awaiting decision.
    pub call_id: ToolCallId,
    /// Tool name requested by the model.
    pub tool_name: String,
    /// Structured JSON arguments proposed by the model.
    pub input: serde_json::Value,
    /// Safety capability classification of the tool.
    pub capability: CapabilityKind,
    /// Policy engine's human-readable explanation for asking.
    pub reason: String,
    /// Core-computed approval options (exact buttons & session scope to render).
    pub options: ApprovalOptions,
    /// Highlight `[OUTSIDE SANDBOX]` warning banner when sandbox bypass/override is requested.
    pub outside_sandbox: bool,
    /// Highlight `[SANDBOX RETRY]` warning banner when retrying a sandbox-blocked command.
    pub sandbox_retry: bool,
}

/// View model for a pending `ask_user` clarification prompt docked above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingQuestionView {
    /// Owning turn ID.
    pub turn_id: TurnId,
    /// Tool call ID awaiting user answer.
    pub call_id: ToolCallId,
    /// Structured question prompt and preset choices.
    pub request: UserQuestionRequest,
}

/// Active view displayed inside the collapsible left sidebar (`Threads` or `Files`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarTab {
    /// Cross-project conversation thread history.
    #[default]
    Threads,
    /// Workspace file tree and file manager.
    Files,
}

impl SidebarTab {
    /// All sidebar tabs in canonical segmented-control order.
    pub const ALL: [Self; 2] = [Self::Threads, Self::Files];

    /// Human-readable short segment label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Threads => "Threads",
            Self::Files => "Files",
        }
    }
}

/// Active tab selected in the right-hand collapsible inspector drawer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectorTab {
    /// Workspace file changes & unified diff preview / restore.
    #[default]
    #[serde(alias = "context", alias = "timeline")]
    Changes,
    /// Git working-tree status, commit history, GitHub PR status/creation, and AI code review.
    Git,
    /// Interactive PTY shell and session background shell jobs.
    Terminal,
}

impl InspectorTab {
    /// All inspector tabs in canonical display order.
    pub const ALL: [Self; 3] = [Self::Changes, Self::Git, Self::Terminal];

    /// Human-readable 1-word tab label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Changes => "Changes",
            Self::Git => "Git",
            Self::Terminal => "Terminal",
        }
    }
}

/// Left-rail navigation section inside the Settings modal split sheet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSection {
    /// Theme and desktop notification preferences.
    #[default]
    Appearance,
    /// Provider credentials/gateways, defaults, `models.dev` sync, and custom models.
    Models,
    /// Delegated approval policy and external reviewer profiles.
    Approver,
    /// OS process sandbox status and path/cache/secret policies.
    Sandbox,
    /// Static permission rules, project `.medal.toml` trust, and config reload.
    Permissions,
    /// Discovered skills, memory files, guardrails, and `[resume]` preferences.
    Runtime,
}

impl SettingsSection {
    /// All settings sections in canonical sidebar rail order.
    pub const ALL: [Self; 6] = [
        Self::Appearance,
        Self::Models,
        Self::Approver,
        Self::Sandbox,
        Self::Permissions,
        Self::Runtime,
    ];

    /// Human-readable section label rendered in the Settings rail.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Models => "Models",
            Self::Approver => "Approver",
            Self::Sandbox => "Sandbox",
            Self::Permissions => "Permissions",
            Self::Runtime => "Runtime",
        }
    }
}

/// High-impact action requiring explicit user confirmation via the modal dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    /// Switching to `PolicyMode::Yolo` (disables approvals and OS sandbox).
    EnableYoloMode,
    /// Permanently deleting a persisted session log from disk.
    DeleteSession {
        /// Target session ID.
        session_id: SessionId,
        /// Display title shown in the confirmation prompt.
        title: String,
    },
    /// Restoring a single tracked file to its pre-edit snapshot.
    RestoreSingleFile {
        /// Starting turn number for the change query.
        from_turn: usize,
        /// 1-based row index in the change summary.
        index: usize,
        /// Relative path shown in the confirmation prompt.
        path: String,
    },
    /// Restoring all tracked files in the queried range.
    RestoreAllFiles {
        /// Starting turn number for the change query.
        from_turn: usize,
        /// Number of files affected.
        file_count: usize,
    },
    /// Rewinding the session branch and restoring workspace files to a historical turn.
    RewindWithRestore {
        /// Target rewind anchor.
        point: RewindPoint,
    },
    /// Removing stored credentials for a provider.
    RemoveProviderAuth {
        /// Provider ID to remove.
        provider_id: String,
    },
    /// Permanently deleting a file or folder from the active workspace via the sidebar file manager.
    DeleteWorkspacePath {
        /// Absolute filesystem path to delete.
        path: PathBuf,
        /// Workspace-relative display path shown in the confirmation prompt.
        relative_path: String,
        /// Whether the target entry is a directory.
        is_dir: bool,
    },
}

/// Active top-level modal overlay displayed above the main workbench shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveModal {
    /// Provider onboarding / API key / custom gateway configuration and probe modal.
    Auth {
        /// Optional preselected provider ID.
        initial_provider: Option<String>,
        /// When `true`, the active provider is unconfigured and the modal highlights setup guidance.
        required: bool,
    },
    /// `Cmd+P` fuzzy model & reasoning effort switcher overlay.
    ModelPicker,
    /// Application settings, appearance, permission rules, sandbox policy, and credentials panel.
    Settings,
    /// Confirmation sheet for a destructive or security-sensitive action.
    Confirm(ConfirmAction),
}

/// User theme preference persisted in `~/.medal/desktop.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the operating system appearance live.
    #[default]
    System,
    /// Force Light theme.
    Light,
    /// Force Dark theme.
    Dark,
}

impl ThemePreference {
    /// Human-readable label shown in the Settings modal.
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Persisted main window geometry in logical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    /// Window origin X coordinate.
    pub x: f32,
    /// Window origin Y coordinate.
    pub y: f32,
    /// Window width.
    pub width: f32,
    /// Window height.
    pub height: f32,
}

/// Desktop client preferences persisted in `~/.medal/desktop.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopPreferences {
    /// Schema version for forward-compatible migrations.
    pub version: u32,
    /// Theme override (`System` / `Light` / `Dark`).
    pub theme: ThemePreference,
    /// Whether the left sidebar is open.
    pub sidebar_visible: bool,
    /// Width of the left sidebar in logical pixels.
    pub sidebar_width: f32,
    /// Last active left sidebar mode (`Threads` or `Files`).
    #[serde(default)]
    pub active_sidebar_tab: SidebarTab,
    /// Whether the right inspector drawer is open.
    pub inspector_visible: bool,
    /// Width of the right inspector drawer in logical pixels.
    pub inspector_width: f32,
    /// Last active right inspector tab.
    pub active_inspector_tab: InspectorTab,
    /// Restored window bounds, if previously saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_geometry: Option<WindowGeometry>,
    /// Recently opened workspace directories (most recent first).
    pub recent_workspaces: Vec<PathBuf>,
    /// Workspace directories currently collapsed in the sidebar project tree.
    #[serde(default)]
    pub collapsed_workspaces: Vec<PathBuf>,
    /// Most recently opened session ID per workspace root.
    pub last_session_by_workspace: BTreeMap<PathBuf, SessionId>,
    /// Whether background macOS notifications are enabled when unfocused.
    pub notifications_enabled: bool,
    /// Canonical `provider_id/model_id` identifiers explicitly enabled in Settings for the
    /// composer model menu.
    #[serde(default)]
    pub enabled_models: Vec<String>,
}

impl Default for DesktopPreferences {
    fn default() -> Self {
        Self {
            version: 1,
            theme: ThemePreference::System,
            sidebar_visible: true,
            sidebar_width: metrics::SIDEBAR_DEFAULT_WIDTH,
            active_sidebar_tab: SidebarTab::Threads,
            inspector_visible: false,
            inspector_width: metrics::INSPECTOR_DEFAULT_WIDTH,
            active_inspector_tab: InspectorTab::Changes,
            window_geometry: None,
            recent_workspaces: Vec::new(),
            collapsed_workspaces: Vec::new(),
            last_session_by_workspace: BTreeMap::new(),
            notifications_enabled: true,
            enabled_models: Vec::new(),
        }
    }
}

/// Fuzzy search match returned by the workspace file indexer for `@path` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileMatch {
    /// Workspace-relative POSIX-style display path (e.g. `"src/ui/shell.rs"`).
    pub relative_path: String,
    /// Absolute path on disk.
    pub absolute_path: PathBuf,
    /// Whether this entry is a directory.
    pub is_dir: bool,
    /// Ranking score (higher is a better match).
    pub score: i32,
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_inspector_preferences_open_changes() {
        for old in ["context", "timeline"] {
            let tab: super::InspectorTab = serde_json::from_value(serde_json::json!(old)).unwrap();
            assert_eq!(tab, super::InspectorTab::Changes);
        }
    }

    use super::*;

    #[test]
    fn desktop_preferences_round_trip_json() {
        let prefs = DesktopPreferences::default();
        let encoded = serde_json::to_string(&prefs).expect("serialize default preferences");
        let decoded: DesktopPreferences =
            serde_json::from_str(&encoded).expect("deserialize default preferences");
        assert_eq!(prefs, decoded);
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.collapsed_workspaces, Vec::<PathBuf>::new());
    }

    #[test]
    fn desktop_preferences_legacy_json_without_collapsed_workspaces_defaults_empty() {
        let legacy_json = r#"{
            "version": 1,
            "theme": "dark",
            "sidebar_visible": true,
            "sidebar_width": 260.0,
            "inspector_visible": false,
            "inspector_width": 420.0,
            "active_inspector_tab": "changes",
            "recent_workspaces": ["/work/medal"],
            "last_session_by_workspace": {},
            "notifications_enabled": true
        }"#;
        let decoded: DesktopPreferences =
            serde_json::from_str(legacy_json).expect("deserialize legacy desktop.json");
        assert_eq!(decoded.theme, ThemePreference::Dark);
        assert_eq!(
            decoded.recent_workspaces,
            vec![PathBuf::from("/work/medal")]
        );
        assert_eq!(decoded.collapsed_workspaces, Vec::<PathBuf>::new());
    }

    #[test]
    fn streaming_draft_clear_step_buffers_preserves_turn_id() {
        let turn_id = TurnId::new();
        let mut draft = StreamingDraft {
            turn_id: Some(turn_id),
            thinking: "step 1 thought".to_owned(),
            text: "partial output".to_owned(),
            active_tools: Vec::new(),
            started_at_ms: Some(1_700_000_000_000),
        };
        draft.clear_step_buffers();
        assert_eq!(draft.turn_id, Some(turn_id));
        assert_eq!(draft.started_at_ms, Some(1_700_000_000_000));
        assert!(draft.is_empty());
    }
}
