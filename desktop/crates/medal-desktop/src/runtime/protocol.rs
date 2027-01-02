//! Frozen bridge protocol between the GPUI main thread and background Tokio `SessionBridge` actors.
//!
//! All messages crossing the UI ↔ runtime boundary are plain owned values so neither side ever
//! shares locks or touches the other's executor.

use std::fmt;
use std::path::PathBuf;

use medal_app::auth::ProviderAuthUpdate;
use medal_app::sandbox::SandboxPolicyUpdate;
use medal_app::workspace::Status as WorkspaceChangeStatus;
use medal_core::{PolicyRule, RewindPoint, SessionStatus};
use medal_protocol::model::ModelOption;
use medal_protocol::{
    AgentEvent, ApprovalDecision, EntryId, ModelPricing, PolicyMode, ReasoningEffort, SessionEntry,
    SessionId, SessionMeta, ThinkingConfig, ToolCallId, TurnId, UserQuestionResponse, WireProtocol,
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
        let fallback_title = format!("Session {}", &meta.id.to_string()[..8]);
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
    /// Restore a single tracked file (`Some(index)`) or all tracked files (`None`).
    RestoreChange {
        /// Inclusive starting turn number (`>= 1`).
        from_turn: usize,
        /// Optional 1-based row index; `None` restores all tracked files in range.
        index: Option<usize>,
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
    /// Query fresh [`RewindPoint`] entries for the Timeline inspector tab.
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
            Self::RestoreChange { from_turn, index } => f
                .debug_struct("RestoreChange")
                .field("from_turn", from_turn)
                .field("index", index)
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
    /// Raw protocol [`AgentEvent`] forwarded verbatim at semantic boundaries.
    Agent(AgentEvent),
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
    /// Updated list of active-branch rewind anchors for the Timeline inspector tab.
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
    /// Target session is locked by another running Medal process (e.g. CLI `medal -r`).
    SessionBusy {
        /// Conflicting session ID.
        session_id: SessionId,
        /// User-facing diagnostic explaining the lock conflict.
        message: String,
    },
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
