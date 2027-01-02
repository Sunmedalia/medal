//! Pure-function [`BridgeEvent`] and [`AgentEvent`] state reducer for Medal Desktop.
//!
//! Every transition operates synchronously on [`SessionModel`] with zero GPU, GPUI, or I/O
//! dependencies, returning structured [`ReducerEffects`] so the GPUI shell can splice virtualized
//! `ListState` ranges, trigger background refreshes, and dispatch desktop notifications cleanly.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use medal_core::{PolicyRule, RewindPoint, SessionStatus};
use medal_protocol::{
    AgentEvent, ApprovalOptions, CapabilityKind, EntryId, EntryPayload, ModelPricing, PolicyMode,
    SessionEntry, SessionId, StopReason, ThinkingConfig, TodoItem, TokenUsage, ToolCallId, TurnId,
    UserQuestionRequest, collapse_whitespace_preview, derive_active_branch_meta,
};
use serde_json::Value;

use crate::runtime::protocol::{
    AttachmentDraft, BgJobView, BridgeEvent, CatalogModelChoice, ChangesSummaryView,
    ConfigSnapshot, GitOverviewView, ProviderAuthSummary, TabStatus,
};

use crate::state::transcript::{
    MAX_SESSION_IMAGE_PREVIEW_BYTES, attachment_draft_to_chip, enforce_image_preview_budget,
    extract_unified_diff, format_tool_header, format_tool_target, hydrate_entries_with_id_start,
    trim_settled_tool_input,
};
use crate::state::types::{
    DesktopTranscriptItem, PendingApprovalView, PendingQuestionView, SessionRevisions,
    StreamingDraft, TabMetaSnapshot, ToolCardState, ToolStatus, UserAttachmentChip,
};

/// Maximum number of non-empty live progress lines retained per running tool card.
pub const MAX_TOOL_PROGRESS_LINES: usize = 20;
/// Maximum byte length retained per live progress line in `tool_progress_tails`.
const MAX_TOOL_PROGRESS_LINE_BYTES: usize = 512;
/// Desktop notification payload returned by the reducer when the user's attention is requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotice {
    /// Short notification title (e.g. `"Approval Required"`, `"Input Requested"`, `"Turn Complete"`).
    pub title: String,
    /// Human-readable notification body.
    pub body: String,
    /// Whether the notice represents an error condition.
    pub is_error: bool,
}

/// Side-effect signals emitted by [`apply_bridge_event`] for the GPUI shell to act on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ReducerEffects {
    /// Whether the transcript changed in a way that should bump auto-scroll if pinned to bottom.
    pub needs_scroll_bump: bool,
    /// Earliest modified, inserted, or truncated index in [`SessionModel::items`] for efficient
    /// `gpui::ListState::splice`.
    pub items_changed_from: Option<usize>,
    /// Whether the entire transcript list was replaced (e.g. `SessionOpened`) and requires a full
    /// `gpui::ListState::reset`.
    pub full_list_reset: bool,
    /// Whether the uncommitted [`StreamingDraft`] region changed.
    pub streaming_changed: bool,
    /// Optional notification to deliver when the desktop window is unfocused.
    pub notify_user: Option<DesktopNotice>,
    /// Whether the shell should send `UiCommand::RefreshChanges`.
    pub refresh_changes: bool,
    /// Whether the shell should send `UiCommand::RefreshStatus`.
    pub refresh_status: bool,
    /// Whether the shell should send `UiCommand::RefreshRewindPoints`.
    pub refresh_rewind_points: bool,
    /// Whether the shell should open provider authentication onboarding (`!provider_ready`).
    pub open_auth_modal: bool,
    /// Whether tab-level metadata (status badge, title, branch, model) changed.
    pub tab_meta_changed: bool,
    /// Whether `BridgeEvent::CatalogUpdated` refreshed catalog models/auth/rules.
    pub catalog_updated: bool,
    /// Whether `BridgeEvent::ConfigSnapshot` refreshed live config, skills, memory, or sandbox prefs.
    pub config_updated: bool,
    /// Whether `BridgeEvent::ChangesUpdated` replaced the tracked workspace change summary.
    pub changes_updated: bool,
    /// Whether the workspace file index should be refreshed (e.g. after file-mutating turns or branch switch).
    pub refresh_workspace_index: bool,
    /// Whether the session bridge terminated (`BridgeEvent::BridgeClosed`).
    pub bridge_closed: bool,
}

impl ReducerEffects {
    /// Record that [`SessionModel::items`] was mutated at or after `index`.
    pub fn record_item_change(&mut self, index: usize) {
        self.items_changed_from = Some(match self.items_changed_from {
            Some(existing) => existing.min(index),
            None => index,
        });
    }

    /// Fold another [`ReducerEffects`] into `self` when applying a batch of events.
    pub fn merge(&mut self, other: Self) {
        self.needs_scroll_bump |= other.needs_scroll_bump;
        if let Some(idx) = other.items_changed_from {
            self.record_item_change(idx);
        }
        self.full_list_reset |= other.full_list_reset;
        self.streaming_changed |= other.streaming_changed;
        if let Some(notice) = other.notify_user {
            self.notify_user = Some(notice);
        }
        self.refresh_changes |= other.refresh_changes;
        self.refresh_status |= other.refresh_status;
        self.refresh_rewind_points |= other.refresh_rewind_points;
        self.open_auth_modal |= other.open_auth_modal;
        self.tab_meta_changed |= other.tab_meta_changed;
        self.catalog_updated |= other.catalog_updated;
        self.config_updated |= other.config_updated;
        self.changes_updated |= other.changes_updated;
        self.refresh_workspace_index |= other.refresh_workspace_index;
        self.bridge_closed |= other.bridge_closed;
    }
}

/// Pure-data state model for a single Medal workspace tab / session (zero GPUI dependency).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct SessionModel {
    /// Active session identifier once opened.
    pub session_id: Option<SessionId>,
    /// Display title derived from explicit rename or first user prompt.
    pub title: Option<String>,
    /// Canonical workspace root directory for this tab.
    pub workspace_root: PathBuf,
    /// Active Git branch name, if detected.
    pub git_branch: Option<String>,
    /// Active model identifier.
    pub model_id: String,
    /// Active provider identifier.
    pub provider_id: String,
    /// Effective permission policy mode.
    pub policy_mode: PolicyMode,
    /// Effective extended thinking / reasoning configuration.
    pub thinking: ThinkingConfig,
    /// Whether OS process sandboxing is currently enabled.
    pub sandbox_enabled: bool,
    /// Whether the active provider has usable credentials.
    pub provider_ready: bool,
    /// Optional model pricing table used for USD cost estimation.
    pub pricing: Option<ModelPricing>,
    /// Latest known active-branch `HEAD` DAG entry ID.
    pub head_entry_id: Option<EntryId>,

    /// Flattened committed transcript items rendered by `gpui::ListState`.
    pub items: Vec<DesktopTranscriptItem>,
    /// Next monotonic item ID allocated for new transcript items and tool cards.
    pub next_item_id: u64,
    /// Monotonic counter bumped on every `SessionOpened` (including same-session `Fork`/`Rewind`)
    /// so UI caches keyed by item ID invalidate even when `session_id` is unchanged.
    pub hydration_generation: u64,
    /// Per-domain revision counters so observing views can skip unnecessary `cx.notify()` redraws.
    pub revisions: SessionRevisions,
    /// Monotonic counter bumped whenever an error notice or agent error is recorded so observers
    /// detect consecutive identical errors instead of comparing only `last_error` text.
    pub error_seq: u64,

    /// Currently executing turn ID, if a turn is active.
    pub active_turn_id: Option<TurnId>,
    /// Whether a turn is actively streaming or executing tools.
    pub is_busy: bool,
    /// Whether an asynchronous manual context compaction task is currently running.
    pub compacting: bool,
    /// High-level execution / attention indicator rendered on the tab strip.
    pub tab_status: TabStatus,
    /// Uncommitted streaming state for the active inference step.
    pub streaming: StreamingDraft,
    /// Index in `items` marking the boundary of already-committed steps; `StepRetry` and
    /// `ModelStepReset` truncate any uncommitted items beyond this watermark.
    step_items_watermark: usize,
    /// Whether a file-mutating tool succeeded during the active turn (signals workspace re-index).
    turn_mutated_files: bool,
    /// Bounded live progress line tail per active tool call (max [`MAX_TOOL_PROGRESS_LINES`]).
    tool_progress_tails: HashMap<ToolCallId, VecDeque<String>>,
    /// Per-tool start timestamp (UTC Unix ms) for duration computation.
    tool_started_ms: HashMap<ToolCallId, i64>,
    /// Captured wall-clock execution duration (ms) for completed live tool calls.
    pub tool_durations_ms: HashMap<ToolCallId, u64>,
    /// Transient retry or step-reset status banner shown while backing off.
    pub retry_banner: Option<String>,

    /// Front-of-queue human-in-the-loop tool approval request docked above the composer.
    pub pending_approval: Option<PendingApprovalView>,
    /// Additional tool approval requests queued behind [`Self::pending_approval`].
    pub approval_queue: VecDeque<PendingApprovalView>,
    /// Front-of-queue `ask_user` question docked above the composer.
    pub pending_question: Option<PendingQuestionView>,
    /// Additional `ask_user` questions queued behind [`Self::pending_question`].
    pub question_queue: VecDeque<PendingQuestionView>,

    /// Live structured task list from `todo_write` / `StatusUpdated`.
    pub todos: Vec<TodoItem>,
    /// Latest [`SessionStatus`] snapshot (context breakdown, budget, cumulative usage).
    pub status: Option<SessionStatus>,
    /// Session-wide accumulated token usage across turns.
    pub cumulative_usage: TokenUsage,
    /// Estimated cumulative session USD cost, if pricing is available.
    pub estimated_cost_usd: Option<f64>,

    /// Inclusive starting turn used for the latest workspace changes summary.
    pub changes_from_turn: usize,
    /// Latest workspace changes summary for the Changes inspector tab.
    pub changes: ChangesSummaryView,
    /// Most recently loaded unified diff preview `(path, diff_text)`.
    pub loaded_change_diff: Option<(String, String)>,
    /// True while an async tracked-change diff preview request is in flight.
    pub change_diff_loading: bool,
    /// Latest tracked-change diff preview error diagnostic, if the last request failed.
    pub change_diff_error: Option<String>,
    /// Monotonic request ID for tracked-change diff previews (rejects stale responses).
    pub change_diff_request_id: u64,
    /// Active-branch rewind anchors for inline chat rewind actions.
    pub rewind_points: Vec<RewindPoint>,
    /// Optional raw user prompt returned by `RewindCompleted` to prefill the composer.
    pub pending_composer_prefill: Option<String>,

    /// Latest status message emitted after saving or removing provider credentials.
    pub auth_status_message: Option<String>,
    /// Latest live provider connectivity probe result.
    pub last_probe_result: Option<Result<String, String>>,
    /// Shared model catalog choices reported by the bridge (`Arc` avoids multi-copy clones).
    pub catalog_models: Arc<Vec<CatalogModelChoice>>,
    /// Cached sanitized provider credential summaries reported by the bridge.
    pub configured_providers: Vec<ProviderAuthSummary>,
    /// Cached static permission rules reported by the bridge.
    pub permission_rules: Vec<PolicyRule>,
    /// Latest live configuration snapshot (approval, sandbox prefs, custom models, skills, memory, runtime).
    pub config_snapshot: Option<ConfigSnapshot>,
    /// Latest delegated approver dry-run test result.
    pub last_approver_test: Option<Result<String, String>>,
    /// Latest `models.dev` catalog sync result.
    pub last_models_sync: Option<Result<usize, String>>,
    /// Latest workspace Git working-tree, commits, and GitHub PR overview.
    pub git_overview: Option<GitOverviewView>,
    /// Detected default base branch (from `origin/HEAD` or local `main`/`master`).
    pub git_default_base_branch: Option<String>,
    /// True until Git finishes switching or creating a branch.
    pub branch_pending: bool,
    /// Most recent failed branch operation, for the inline picker.
    pub branch_error: Option<String>,
    /// True while a Git working-tree mutation (stage/unstage/discard/commit/push) is in flight.
    pub git_action_pending: bool,
    /// Most recent Git working-tree action error diagnostic.
    pub git_action_error: Option<String>,
    /// Most recently loaded Git file, commit, or branch diff `(title, diff_text)`.
    pub loaded_git_diff: Option<(String, String)>,
    /// Staged flag associated with [`Self::loaded_git_diff`] (`Some(true)` staged, `Some(false)` unstaged, `None` commit/branch).
    pub loaded_git_diff_staged: Option<bool>,
    /// True while an async Git diff load request is in flight.
    pub git_diff_loading: bool,
    /// Most recent Git diff load error diagnostic.
    pub git_diff_error: Option<String>,
    /// Monotonic request ID for Git diff loads (rejects stale responses).
    pub git_diff_request_id: u64,
    /// True while an AI code-review prompt is being prepared/submitted.
    pub review_submitting: bool,
    /// Monotonic sequence number for AI code review requests (prevents repeat-error deadlocks).
    pub review_request_seq: u64,
    /// Most recent AI code-review preparation/submission error diagnostic.
    pub review_error: Option<String>,
    /// Latest `gh pr create` result (`Ok(url)` or `Err(message)`).
    pub last_pr_result: Option<Result<String, String>>,
    /// Session background shell jobs reported by `BackgroundShellManager`.
    pub bg_jobs: Vec<BgJobView>,
    /// Most recently peeked background job output `(job_id, stdout, stderr)`.
    pub bg_job_output: Option<(String, String, String)>,
    /// Diagnostic message if the target session is locked by another process (`SessionBusy`).
    pub session_busy_error: Option<String>,
    /// Most recent configuration/control error (`BridgeEvent::ConfigError`).
    pub config_error: Option<String>,
    /// Monotonic sequence number for [`Self::config_error`] updates.
    pub config_error_seq: u64,
    /// Most recent error message surfaced in this session.
    pub last_error: Option<String>,
    /// Whether the underlying `SessionBridge` actor has terminated.
    pub bridge_closed: bool,
}

impl SessionModel {
    /// Create a fresh empty [`SessionModel`] bound to `workspace_root`.
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            session_id: None,
            title: None,
            workspace_root,
            git_branch: None,
            model_id: String::new(),
            provider_id: String::new(),
            policy_mode: PolicyMode::Standard,
            thinking: ThinkingConfig::disabled(),
            sandbox_enabled: true,
            provider_ready: true,
            pricing: None,
            head_entry_id: None,
            items: Vec::new(),
            next_item_id: 1,
            hydration_generation: 0,
            revisions: SessionRevisions::default(),
            error_seq: 0,
            active_turn_id: None,
            is_busy: false,
            compacting: false,
            tab_status: TabStatus::Idle,
            streaming: StreamingDraft::default(),
            step_items_watermark: 0,
            turn_mutated_files: false,
            tool_progress_tails: HashMap::new(),
            tool_started_ms: HashMap::new(),
            tool_durations_ms: HashMap::new(),
            retry_banner: None,
            pending_approval: None,
            approval_queue: VecDeque::new(),
            pending_question: None,
            question_queue: VecDeque::new(),
            todos: Vec::new(),
            status: None,
            cumulative_usage: TokenUsage::default(),
            estimated_cost_usd: None,
            changes_from_turn: 1,
            changes: ChangesSummaryView::default(),
            loaded_change_diff: None,
            change_diff_loading: false,
            change_diff_error: None,
            change_diff_request_id: 0,
            rewind_points: Vec::new(),
            pending_composer_prefill: None,
            auth_status_message: None,
            last_probe_result: None,
            catalog_models: Arc::new(Vec::new()),
            configured_providers: Vec::new(),
            permission_rules: Vec::new(),
            config_snapshot: None,
            last_approver_test: None,
            last_models_sync: None,
            git_overview: None,
            git_default_base_branch: None,
            branch_pending: false,
            branch_error: None,
            git_action_pending: false,
            git_action_error: None,
            loaded_git_diff: None,
            loaded_git_diff_staged: None,
            git_diff_loading: false,
            git_diff_error: None,
            git_diff_request_id: 0,
            review_submitting: false,
            review_request_seq: 0,
            review_error: None,
            last_pr_result: None,
            bg_jobs: Vec::new(),
            bg_job_output: None,
            session_busy_error: None,
            config_error: None,
            config_error_seq: 0,
            last_error: None,
            bridge_closed: false,
        }
    }

    /// Build a lightweight [`TabMetaSnapshot`] without cloning transcript items or heavy caches.
    pub fn tab_meta_snapshot(&self) -> TabMetaSnapshot {
        TabMetaSnapshot {
            session_id: self.session_id,
            workspace_root: self.workspace_root.clone(),
            display_title: self.display_title(),
            session_title: self.title.clone(),
            git_branch: self.git_branch.clone(),
            tab_status: self.tab_status,
            pending_attention_count: self.pending_attention_count(),
        }
    }

    /// Resolve the best default base branch for PR/base-branch review (`PR base_ref` ->
    /// `origin/HEAD` -> local `main`/`master` -> `"main"`).
    pub fn effective_default_base_branch(&self) -> &str {
        if let Some(pr_base) = self
            .git_overview
            .as_ref()
            .and_then(|ov| match &ov.pr_state {
                crate::runtime::protocol::GhPrState::Ready(pr) => {
                    let trimmed = pr.base_ref.trim();
                    (!trimmed.is_empty()).then_some(trimmed)
                }
                _ => None,
            })
        {
            return pr_base;
        }
        if let Some(detected) = self
            .git_default_base_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return detected;
        }
        if let Some(inferred) = self
            .git_overview
            .as_ref()
            .and_then(GitOverviewView::infer_default_base_branch)
        {
            return inferred;
        }
        "main"
    }

    /// Mark a tracked-change diff preview request as loading and allocate its monotonic `request_id`.
    pub fn begin_change_diff_load(&mut self) -> u64 {
        self.change_diff_request_id = self.change_diff_request_id.wrapping_add(1).max(1);
        self.change_diff_loading = true;
        self.change_diff_error = None;
        self.loaded_change_diff = None;
        self.revisions.bump_changes();
        self.change_diff_request_id
    }

    /// Mark a Git diff load request as loading and allocate its monotonic `request_id`.
    pub fn begin_git_diff_load(&mut self) -> u64 {
        self.git_diff_request_id = self.git_diff_request_id.wrapping_add(1).max(1);
        self.git_diff_loading = true;
        self.git_diff_error = None;
        self.loaded_git_diff = None;
        self.loaded_git_diff_staged = None;
        self.revisions.bump_git();
        self.git_diff_request_id
    }

    /// Mark an async manual context compaction request as in progress.
    pub fn begin_compaction(&mut self) {
        self.compacting = true;
        self.revisions.bump_context();
        self.revisions.bump_composer();
    }

    /// Mark an AI code-review submission as in progress and allocate its monotonic `request_seq`.
    pub fn begin_code_review(&mut self) -> u64 {
        self.review_request_seq = self.review_request_seq.wrapping_add(1).max(1);
        self.review_submitting = true;
        self.review_error = None;
        self.revisions.bump_git();
        self.review_request_seq
    }

    /// Mark a Git working-tree action (stage/unstage/discard/commit/push) as in progress.
    pub fn begin_git_action(&mut self) {
        self.git_action_pending = true;
        self.git_action_error = None;
        self.revisions.bump_git();
    }

    /// Allocate the next monotonic transcript item ID.
    pub fn alloc_item_id(&mut self) -> u64 {
        let id = self.next_item_id;
        self.next_item_id = self.next_item_id.saturating_add(1);
        id
    }

    /// Return the bounded live progress line tail for an active tool call, if any.
    pub fn tool_progress_lines(&self, call_id: &ToolCallId) -> Option<&VecDeque<String>> {
        self.tool_progress_tails.get(call_id)
    }

    /// Return the captured wall-clock execution duration in milliseconds for a live tool call.
    pub fn tool_duration_ms(&self, call_id: &ToolCallId) -> Option<u64> {
        self.tool_durations_ms.get(call_id).copied()
    }

    /// Number of pending human-in-the-loop approvals and questions (including queued items).
    pub fn pending_attention_count(&self) -> usize {
        usize::from(self.pending_approval.is_some())
            .saturating_add(self.approval_queue.len())
            .saturating_add(usize::from(self.pending_question.is_some()))
            .saturating_add(self.question_queue.len())
    }

    /// Short display title for tab headers: explicit/derived session title, workspace basename,
    /// or `"New Session"`.
    pub fn display_title(&self) -> String {
        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return title.to_owned();
        }
        self.workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.trim().is_empty())
            .map_or_else(|| "New Session".to_owned(), str::to_owned)
    }

    /// Optimistically append a submitted user prompt (and optional staged attachments) to the
    /// transcript immediately upon dispatch.
    pub fn push_user_prompt(
        &mut self,
        text: String,
        attachments: &[AttachmentDraft],
        timestamp_ms: i64,
    ) -> ReducerEffects {
        let chips: Vec<UserAttachmentChip> =
            attachments.iter().map(attachment_draft_to_chip).collect();
        self.push_user_message(text, chips, timestamp_ms)
    }

    /// Optimistically append a submitted user message with pre-built attachment chips.
    pub fn push_user_message(
        &mut self,
        text: String,
        attachments: Vec<UserAttachmentChip>,
        timestamp_ms: i64,
    ) -> ReducerEffects {
        let mut effects = ReducerEffects::default();
        if text.trim().is_empty() && attachments.is_empty() {
            return effects;
        }
        self.config_error = None;
        if self.title.is_none() {
            let preview = collapse_whitespace_preview(&text, 60);
            if !preview.is_empty() {
                self.title = Some(preview);
                effects.tab_meta_changed = true;
            }
        }
        let had_attachments = !attachments.is_empty();
        let idx = self.items.len();
        let id = self.alloc_item_id();
        self.items.push(DesktopTranscriptItem::UserMessage {
            id,
            entry_id: None,
            text,
            attachments,
            timestamp_ms,
        });
        if had_attachments {
            enforce_image_preview_budget(&mut self.items, MAX_SESSION_IMAGE_PREVIEW_BYTES);
        }
        self.step_items_watermark = self.items.len();
        self.revisions.bump_transcript();
        self.revisions.bump_composer();
        if effects.tab_meta_changed {
            self.revisions.bump_header();
            self.revisions.bump_sidebar_meta();
        }
        effects.record_item_change(idx);
        effects.needs_scroll_bump = true;
        effects
    }

    /// Dismiss the current pending approval (if `call_id` matches or is `None`) or evict a
    /// matching queued approval out of order, promoting the next queued approval when the head
    /// is removed.
    pub fn clear_pending_approval(&mut self, call_id: Option<&ToolCallId>) -> bool {
        let head_matches = match (&self.pending_approval, call_id) {
            (Some(pending), Some(target)) => pending.call_id == *target,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if head_matches {
            self.pending_approval = self.approval_queue.pop_front();
            self.recompute_tab_status();
            self.revisions.bump_approval();
            self.revisions.bump_header();
            self.revisions.bump_sidebar_meta();
            return true;
        }
        if let Some(target) = call_id
            && let Some(pos) = self
                .approval_queue
                .iter()
                .position(|queued| queued.call_id == *target)
        {
            let _ = self.approval_queue.remove(pos);
            self.recompute_tab_status();
            self.revisions.bump_approval();
            self.revisions.bump_header();
            self.revisions.bump_sidebar_meta();
            return true;
        }
        false
    }

    /// Dismiss the current pending `ask_user` question (if `call_id` matches or is `None`) or
    /// evict a matching queued question out of order, promoting the next queued question when the
    /// head is removed.
    pub fn clear_pending_question(&mut self, call_id: Option<&ToolCallId>) -> bool {
        let head_matches = match (&self.pending_question, call_id) {
            (Some(pending), Some(target)) => pending.call_id == *target,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if head_matches {
            self.pending_question = self.question_queue.pop_front();
            self.recompute_tab_status();
            self.revisions.bump_question();
            self.revisions.bump_header();
            self.revisions.bump_sidebar_meta();
            return true;
        }
        if let Some(target) = call_id
            && let Some(pos) = self
                .question_queue
                .iter()
                .position(|queued| queued.call_id == *target)
        {
            let _ = self.question_queue.remove(pos);
            self.recompute_tab_status();
            self.revisions.bump_question();
            self.revisions.bump_header();
            self.revisions.bump_sidebar_meta();
            return true;
        }
        false
    }

    /// Dismiss any `SessionBusy` diagnostic and recompute [`Self::tab_status`].
    pub fn clear_session_busy_error(&mut self) -> bool {
        if self.session_busy_error.take().is_some() {
            self.recompute_tab_status();
            self.revisions.bump_sidebar_meta();
            self.revisions.bump_header();
            true
        } else {
            false
        }
    }

    /// Recompute [`Self::tab_status`] from current approval/question queues and execution state.
    pub fn recompute_tab_status(&mut self) {
        if self.pending_approval.is_some() {
            self.tab_status = TabStatus::AwaitingApproval;
        } else if self.pending_question.is_some() {
            self.tab_status = TabStatus::AwaitingQuestion;
        } else if self.is_busy {
            self.tab_status = TabStatus::Running;
        } else if self.session_busy_error.is_some() {
            self.tab_status = TabStatus::Error;
        } else {
            self.tab_status = TabStatus::Idle;
        }
    }

    fn flush_streaming_buffers(&mut self, effects: &mut ReducerEffects) {
        let turn_id = self
            .streaming
            .turn_id
            .or(self.active_turn_id)
            .unwrap_or_default();

        if !self.streaming.thinking.is_empty() {
            let thinking = std::mem::take(&mut self.streaming.thinking);
            if !thinking.trim().is_empty() {
                let idx = self.items.len();
                let id = self.alloc_item_id();
                self.items.push(DesktopTranscriptItem::AssistantThinking {
                    id,
                    turn_id,
                    text: thinking,
                    redacted: false,
                    collapsed: true,
                });
                effects.record_item_change(idx);
                effects.needs_scroll_bump = true;
            }
            effects.streaming_changed = true;
        }

        if !self.streaming.text.is_empty() {
            let markdown = std::mem::take(&mut self.streaming.text);
            if !markdown.trim().is_empty() {
                let idx = self.items.len();
                let id = self.alloc_item_id();
                self.items.push(DesktopTranscriptItem::AssistantText {
                    id,
                    turn_id,
                    markdown,
                });
                effects.record_item_change(idx);
                effects.needs_scroll_bump = true;
            }
            effects.streaming_changed = true;
        }
    }

    fn take_streaming_tool(&mut self, call_id: &ToolCallId) -> Option<ToolCardState> {
        let pos = self
            .streaming
            .active_tools
            .iter()
            .position(|c| c.call_id == *call_id)?;
        Some(self.streaming.active_tools.remove(pos))
    }

    fn find_tool_card_index(&self, call_id: &ToolCallId) -> Option<usize> {
        // Restrict matching to in-flight cards so providers that reuse synthetic wire IDs across
        // steps/turns (e.g. `ollama_call_1`, `gemini_call_1`) never clobber completed history.
        self.items.iter().rposition(|item| {
            matches!(
                item,
                DesktopTranscriptItem::ToolCall(card)
                    if card.call_id == *call_id
                        && matches!(
                            card.status,
                            ToolStatus::StreamingArgs
                                | ToolStatus::PendingApproval
                                | ToolStatus::Running
                        )
            )
        })
    }

    fn finalize_inflight_tools(&mut self, reason: &str, effects: &mut ReducerEffects) {
        let active_tools = std::mem::take(&mut self.streaming.active_tools);
        for mut card in active_tools {
            card.status = ToolStatus::Failed;
            card.is_error = true;
            card.progress_message = None;
            if card.output_preview.is_none() {
                card.output_preview = Some(reason.to_owned());
            }
            let idx = self.items.len();
            self.items
                .push(DesktopTranscriptItem::ToolCall(Box::new(card)));
            effects.record_item_change(idx);
        }
        for (idx, item) in self.items.iter_mut().enumerate() {
            if let DesktopTranscriptItem::ToolCall(card) = item
                && matches!(
                    card.status,
                    ToolStatus::StreamingArgs | ToolStatus::PendingApproval | ToolStatus::Running
                )
            {
                card.status = ToolStatus::Failed;
                card.is_error = true;
                card.progress_message = None;
                if card.output_preview.is_none() {
                    card.output_preview = Some(reason.to_owned());
                }
                effects.record_item_change(idx);
            }
        }
    }

    fn push_system_notice(&mut self, text: String, is_error: bool, effects: &mut ReducerEffects) {
        let idx = self.items.len();
        let id = self.alloc_item_id();
        self.items
            .push(DesktopTranscriptItem::SystemNotice { id, text, is_error });
        self.step_items_watermark = self.items.len();
        self.revisions.bump_transcript();
        effects.record_item_change(idx);
        effects.needs_scroll_bump = true;
    }

    fn rollback_uncommitted_step(&mut self, effects: &mut ReducerEffects) {
        let dropped_ids: Vec<ToolCallId> = self
            .streaming
            .active_tools
            .iter()
            .map(|c| c.call_id.clone())
            .collect();
        for cid in dropped_ids {
            self.tool_progress_tails.remove(&cid);
            self.tool_started_ms.remove(&cid);
        }
        self.streaming.clear_step_buffers();
        self.revisions.bump_streaming();
        effects.streaming_changed = true;

        if self.items.len() > self.step_items_watermark {
            let cut = self.step_items_watermark;
            self.items.truncate(cut);
            self.revisions.bump_transcript();
            effects.record_item_change(cut);
        }
    }

    fn refresh_pricing_from_catalog(&mut self) {
        if self.catalog_models.is_empty() {
            return;
        }
        let matched = self
            .catalog_models
            .iter()
            .find(|m| {
                m.model_id == self.model_id
                    && (self.provider_id.is_empty() || m.provider_id == self.provider_id)
            })
            .or_else(|| {
                self.catalog_models
                    .iter()
                    .find(|m| m.model_id == self.model_id)
            });

        if let Some(choice) = matched {
            if choice.provider_id != self.provider_id {
                self.provider_id.clone_from(&choice.provider_id);
            }
            self.pricing = choice.pricing;
            self.estimated_cost_usd = self
                .pricing
                .map(|p| p.estimate_cost_usd(self.cumulative_usage));
        } else {
            self.pricing = None;
            self.estimated_cost_usd = None;
        }
    }
}

/// Apply a [`BridgeEvent`] to [`SessionModel`] using the current wall-clock timestamp.
pub fn apply_bridge_event(model: &mut SessionModel, event: BridgeEvent) -> ReducerEffects {
    apply_bridge_event_at(model, event, current_unix_ms())
}

/// Deterministic variant of [`apply_bridge_event`] accepting an explicit UTC millisecond timestamp.
#[allow(clippy::too_many_lines)]
pub fn apply_bridge_event_at(
    model: &mut SessionModel,
    event: BridgeEvent,
    now_ms: i64,
) -> ReducerEffects {
    let mut effects = ReducerEffects::default();

    match event {
        BridgeEvent::SessionOpened {
            session_id,
            workspace_root,
            git_branch,
            model_id,
            provider_id,
            policy_mode,
            thinking,
            sandbox_enabled,
            provider_ready,
            entries,
            pricing,
            warnings,
        } => {
            on_session_opened(
                model,
                SessionOpenedInput {
                    session_id,
                    workspace_root,
                    git_branch,
                    model_id,
                    provider_id,
                    policy_mode,
                    thinking,
                    sandbox_enabled,
                    provider_ready,
                    entries,
                    pricing,
                    warnings,
                },
                &mut effects,
            );
        }
        BridgeEvent::StreamBatch {
            turn_id,
            text_delta,
            thinking_delta,
        } => {
            on_stream_batch(
                model,
                turn_id,
                &text_delta,
                &thinking_delta,
                now_ms,
                &mut effects,
            );
        }
        BridgeEvent::ToolCallDeltaBatch { turn_id, deltas } => {
            for chunk in deltas {
                on_model_tool_call_delta(
                    model,
                    turn_id,
                    chunk.call_id,
                    chunk.name,
                    &chunk.args_delta,
                    now_ms,
                    &mut effects,
                );
            }
        }
        BridgeEvent::ToolProgressBatch { updates } => {
            for chunk in updates {
                on_tool_progress(model, &chunk.call_id, &chunk.message, &mut effects);
            }
        }
        BridgeEvent::Agent(agent_event) => {
            apply_agent_event(model, agent_event, now_ms, &mut effects);
        }
        BridgeEvent::CompactionStarted => {
            model.compacting = true;
            model.revisions.bump_context();
            model.revisions.bump_composer();
        }
        BridgeEvent::CompactionFinished(result) => {
            model.compacting = false;
            model.revisions.bump_context();
            model.revisions.bump_composer();
            if let Err(err) = result {
                model.last_error = Some(err.clone());
                model.push_system_notice(format!("Compaction failed: {err}"), true, &mut effects);
            }
        }
        BridgeEvent::StatusUpdated(status) => {
            on_status_updated(model, status, &mut effects);
        }
        BridgeEvent::CatalogUpdated {
            models,
            configured_providers,
            permission_rules,
        } => {
            model.catalog_models = Arc::new(models);
            model.configured_providers = configured_providers;
            model.permission_rules = permission_rules;
            model.refresh_pricing_from_catalog();
            model.revisions.bump_config();
            model.revisions.bump_modals();
            model.revisions.bump_header();
            effects.catalog_updated = true;
        }
        BridgeEvent::ChangesUpdated { from_turn, summary } => {
            let restored = summary.restored_count;
            model.changes_from_turn = from_turn;
            model.changes = summary;
            model.loaded_change_diff = None;
            model.change_diff_loading = false;
            model.change_diff_error = None;
            model.revisions.bump_changes();
            model.revisions.bump_header();
            effects.changes_updated = true;
            if restored > 0 {
                effects.refresh_workspace_index = true;
            }
        }
        BridgeEvent::ChangeDiffLoaded { path, diff_text } => {
            model.change_diff_loading = false;
            model.change_diff_error = None;
            model.loaded_change_diff = Some((path, diff_text));
            model.revisions.bump_changes();
        }
        BridgeEvent::ChangeDiffResult {
            request_id,
            path,
            result,
        } => {
            if request_id != 0
                && model.change_diff_request_id != 0
                && request_id < model.change_diff_request_id
            {
                return effects;
            }
            model.change_diff_loading = false;
            match result {
                Ok(diff_text) => {
                    model.change_diff_error = None;
                    model.loaded_change_diff = Some((path, diff_text));
                }
                Err(err) => {
                    model.loaded_change_diff = None;
                    model.change_diff_error = Some(err);
                }
            }
            model.revisions.bump_changes();
        }
        BridgeEvent::RewindPointsUpdated(points) => {
            model.rewind_points = points;
            model.revisions.bump_transcript();
        }
        BridgeEvent::RewindCompleted {
            prefill_input,
            restored_files,
        } => {
            model.pending_composer_prefill = prefill_input;
            let notice = if restored_files > 0 {
                format!("Rewound conversation and restored {restored_files} file(s)")
            } else {
                "Rewound conversation (workspace files unchanged)".to_owned()
            };
            model.push_system_notice(notice, false, &mut effects);
            model.revisions.bump_composer();
            effects.refresh_changes = true;
            effects.refresh_status = true;
            effects.refresh_rewind_points = true;
            if restored_files > 0 {
                effects.refresh_workspace_index = true;
            }
        }
        BridgeEvent::AuthSaved {
            message,
            provider_ready,
        } => {
            model.provider_ready = provider_ready;
            model.auth_status_message = Some(message);
            model.config_error = None;
            model.revisions.bump_modals();
            model.revisions.bump_config();
            model.revisions.bump_header();
            model.revisions.bump_composer();
            model.revisions.bump_sidebar_meta();
            effects.tab_meta_changed = true;
        }
        BridgeEvent::ProbeFinished(result) => {
            model.last_probe_result = Some(result);
            model.revisions.bump_modals();
        }
        BridgeEvent::ConfigSnapshot(snapshot) => {
            model.sandbox_enabled = snapshot.sandbox_enabled;
            model.config_snapshot = Some(*snapshot);
            model.revisions.bump_config();
            model.revisions.bump_modals();
            model.revisions.bump_header();
            model.revisions.bump_context();
            effects.config_updated = true;
            effects.tab_meta_changed = true;
        }
        BridgeEvent::ApproverTestFinished(result) => {
            model.last_approver_test = Some(result);
            model.revisions.bump_modals();
        }
        BridgeEvent::ModelsDevSynced(result) => {
            if let Err(err) = &result {
                model.last_error = Some(format!("models.dev sync failed: {err}"));
                model.error_seq = model.error_seq.wrapping_add(1);
            }
            model.last_models_sync = Some(result);
            model.revisions.bump_modals();
            model.revisions.bump_config();
        }
        BridgeEvent::GitBranchFinished(result) => {
            model.branch_pending = false;
            match result {
                Ok(overview) => {
                    model.branch_error = None;
                    model.git_action_error = None;
                    model.git_branch.clone_from(&overview.branch);
                    model.git_overview = Some(overview);
                    model.loaded_git_diff = None;
                    model.loaded_git_diff_staged = None;
                    model.git_diff_loading = false;
                    model.git_diff_error = None;
                    model.loaded_change_diff = None;
                    model.change_diff_loading = false;
                    model.change_diff_error = None;
                    model.last_pr_result = None;
                    model.revisions.bump_git();
                    model.revisions.bump_changes();
                    model.revisions.bump_header();
                    model.revisions.bump_sidebar_meta();
                    effects.tab_meta_changed = true;
                    effects.refresh_changes = true;
                    effects.refresh_workspace_index = true;
                }
                Err(error) => {
                    model.branch_error = Some(error);
                    model.revisions.bump_git();
                }
            }
        }
        BridgeEvent::GitBaseBranchDetected(base) => {
            if model.git_default_base_branch != base {
                model.git_default_base_branch = base;
                model.revisions.bump_git();
            }
        }
        BridgeEvent::GitPrUpdated(pr) => {
            if let Some(overview) = &mut model.git_overview {
                overview.pr_state = pr;
                model.revisions.bump_git();
            }
        }
        BridgeEvent::GitOverviewUpdated(overview) => {
            let branch_changed = model.git_branch != overview.branch;
            if branch_changed {
                model.git_branch.clone_from(&overview.branch);
                effects.tab_meta_changed = true;
                model.revisions.bump_sidebar_meta();
            }
            model.git_overview = Some(overview);
            model.revisions.bump_git();
            model.revisions.bump_header();
        }
        BridgeEvent::GitActionFinished { action, result } => {
            model.git_action_pending = false;
            match result {
                Ok(overview) => {
                    model.git_action_error = None;
                    if model.git_branch != overview.branch {
                        model.git_branch.clone_from(&overview.branch);
                        effects.tab_meta_changed = true;
                        model.revisions.bump_sidebar_meta();
                    }
                    model.git_overview = Some(overview);
                    model.loaded_git_diff = None;
                    model.loaded_git_diff_staged = None;
                    model.git_diff_loading = false;
                    model.git_diff_error = None;
                    model.revisions.bump_git();
                    model.revisions.bump_header();
                    if matches!(action.as_str(), "discard" | "commit") {
                        effects.refresh_changes = true;
                        effects.refresh_workspace_index = true;
                    }
                }
                Err(err) => {
                    model.git_action_error = Some(err.clone());
                    model.last_error = Some(err);
                    model.revisions.bump_git();
                }
            }
        }
        BridgeEvent::GitDiffLoaded { title, diff_text } => {
            model.git_diff_loading = false;
            model.git_diff_error = None;
            model.loaded_git_diff = Some((title, diff_text));
            model.revisions.bump_git();
        }
        BridgeEvent::GitDiffResult {
            request_id,
            title,
            staged,
            result,
        } => {
            if request_id != 0
                && model.git_diff_request_id != 0
                && request_id < model.git_diff_request_id
            {
                return effects;
            }
            model.git_diff_loading = false;
            model.loaded_git_diff_staged = staged;
            match result {
                Ok(diff_text) => {
                    model.git_diff_error = None;
                    model.loaded_git_diff = Some((title, diff_text));
                }
                Err(err) => {
                    model.loaded_git_diff = None;
                    model.git_diff_error = Some(err);
                }
            }
            model.revisions.bump_git();
        }
        BridgeEvent::PrCreated(result) => {
            let notice = match &result {
                Ok(url) => (format!("Pull request created: {url}"), false),
                Err(err) => (format!("Failed to create pull request: {err}"), true),
            };
            model.last_pr_result = Some(result);
            model.push_system_notice(notice.0, notice.1, &mut effects);
            model.revisions.bump_git();
        }
        BridgeEvent::CodeReviewSubmitted { label } => {
            model.review_submitting = false;
            model.review_error = None;
            model.revisions.bump_git();
            let fx = model.push_user_message(label, Vec::new(), now_ms);
            if let Some(idx) = fx.items_changed_from {
                effects.record_item_change(idx);
            }
            effects.needs_scroll_bump |= fx.needs_scroll_bump;
            effects.tab_meta_changed |= fx.tab_meta_changed;
        }
        BridgeEvent::CodeReviewFailed { request_seq, error } => {
            if request_seq == 0
                || model.review_request_seq == 0
                || request_seq >= model.review_request_seq
            {
                model.review_submitting = false;
                model.review_request_seq = model.review_request_seq.max(request_seq);
            }
            model.review_error = Some(error.clone());
            model.last_error = Some(error.clone());
            model.revisions.bump_git();
            model.push_system_notice(format!("Code review failed: {error}"), true, &mut effects);
        }
        BridgeEvent::BgJobsUpdated(jobs) => {
            model.bg_jobs = jobs;
            model.revisions.bump_terminal();
            model.revisions.bump_header();
        }
        BridgeEvent::BgJobOutputLoaded {
            job_id,
            stdout,
            stderr,
        } => {
            model.bg_job_output = Some((job_id, stdout, stderr));
            model.revisions.bump_terminal();
        }
        BridgeEvent::SessionBusy {
            session_id,
            message,
        } => {
            let switching_away_from_live =
                model.session_id.is_some() && model.session_id != Some(session_id);
            model.session_busy_error = Some(message.clone());
            model.last_error = Some(message.clone());
            model.error_seq = model.error_seq.wrapping_add(1);
            if !switching_away_from_live {
                model.is_busy = false;
                model.tab_status = TabStatus::Error;
            }
            model.push_system_notice(
                format!("Session {session_id} is busy: {message}"),
                true,
                &mut effects,
            );
            model.revisions.bump_header();
            model.revisions.bump_sidebar_meta();
            model.revisions.bump_composer();
            effects.tab_meta_changed = true;
        }
        BridgeEvent::ConfigError(text) => {
            model.last_error = Some(text.clone());
            model.error_seq = model.error_seq.wrapping_add(1);
            model.config_error = Some(text);
            model.config_error_seq = model.config_error_seq.wrapping_add(1);
            model.revisions.bump_modals();
            model.revisions.bump_composer();
        }
        BridgeEvent::Notice { text, is_error } => {
            if is_error {
                model.last_error = Some(text.clone());
                model.error_seq = model.error_seq.wrapping_add(1);
                // If the UI set optimistic `is_busy = true` before `TurnStarted` arrived and
                // prompt/review submission failed with an error notice, restore idle state.
                if model.is_busy && model.active_turn_id.is_none() {
                    model.is_busy = false;
                    model.recompute_tab_status();
                    model.revisions.bump_header();
                    model.revisions.bump_sidebar_meta();
                    model.revisions.bump_composer();
                    effects.tab_meta_changed = true;
                }
            }
            model.push_system_notice(text, is_error, &mut effects);
        }
        BridgeEvent::BridgeClosed => {
            model.finalize_inflight_tools("Session closed before tool completed", &mut effects);
            model.branch_pending = false;
            model.git_action_pending = false;
            model.compacting = false;
            model.review_submitting = false;
            model.change_diff_loading = false;
            model.git_diff_loading = false;
            model.bridge_closed = true;
            model.is_busy = false;
            model.active_turn_id = None;
            model.streaming = StreamingDraft::default();
            model.turn_mutated_files = false;
            model.retry_banner = None;
            model.pending_approval = None;
            model.approval_queue.clear();
            model.pending_question = None;
            model.question_queue.clear();
            model.tool_progress_tails.clear();
            model.tool_started_ms.clear();
            if model.tab_status != TabStatus::Error {
                model.tab_status = TabStatus::Idle;
            }
            model.revisions.bump_all();
            effects.bridge_closed = true;
            effects.streaming_changed = true;
            effects.tab_meta_changed = true;
        }
    }

    effects
}

struct SessionOpenedInput {
    session_id: SessionId,
    workspace_root: PathBuf,
    git_branch: Option<String>,
    model_id: String,
    provider_id: String,
    policy_mode: PolicyMode,
    thinking: ThinkingConfig,
    sandbox_enabled: bool,
    provider_ready: bool,
    entries: Vec<SessionEntry>,
    pricing: Option<ModelPricing>,
    warnings: Vec<String>,
}

fn on_session_opened(
    model: &mut SessionModel,
    input: SessionOpenedInput,
    effects: &mut ReducerEffects,
) {
    model.hydration_generation = model.hydration_generation.wrapping_add(1);
    model.next_item_id = 1;
    let mut items =
        hydrate_entries_with_id_start(&input.entries, input.pricing, &mut model.next_item_id);

    let branch_meta = derive_active_branch_meta(input.entries.iter());
    let mut cumulative_usage = TokenUsage::default();
    for entry in &input.entries {
        match &entry.payload {
            EntryPayload::AssistantMessage { usage, .. }
            | EntryPayload::CompactionCheckpoint { usage, .. } => {
                cumulative_usage.accumulate(usage);
            }
            EntryPayload::ToolResults {
                delegated_usage, ..
            } => {
                cumulative_usage.accumulate(delegated_usage);
            }
            _ => {}
        }
    }

    for warning in input.warnings {
        if !warning.trim().is_empty() {
            items.push(DesktopTranscriptItem::SystemNotice {
                id: model.alloc_item_id(),
                text: warning,
                is_error: false,
            });
        }
    }

    model.session_id = Some(input.session_id);
    model.title = branch_meta.title.or(branch_meta.first_user_title);
    model.workspace_root = input.workspace_root;
    model.git_branch = input.git_branch;
    model.model_id = input.model_id;
    model.provider_id = input.provider_id;
    model.policy_mode = input.policy_mode;
    model.thinking = input.thinking;
    model.sandbox_enabled = input.sandbox_enabled;
    model.provider_ready = input.provider_ready;
    model.pricing = input.pricing;
    model.head_entry_id = input.entries.last().map(|e| e.id);
    model.items = items;
    model.todos = branch_meta.todos;
    model.cumulative_usage = cumulative_usage;
    model.estimated_cost_usd = input.pricing.map(|p| p.estimate_cost_usd(cumulative_usage));

    model.active_turn_id = None;
    model.is_busy = false;
    model.compacting = false;
    model.tab_status = TabStatus::Idle;
    model.streaming = StreamingDraft::default();
    model.step_items_watermark = model.items.len();
    model.turn_mutated_files = false;
    model.tool_progress_tails.clear();
    model.tool_started_ms.clear();
    model.tool_durations_ms.clear();
    model.retry_banner = None;
    model.pending_approval = None;
    model.approval_queue.clear();
    model.pending_question = None;
    model.question_queue.clear();
    model.status = None;
    model.changes_from_turn = 1;
    model.changes = ChangesSummaryView::default();
    model.loaded_change_diff = None;
    model.change_diff_loading = false;
    model.change_diff_error = None;
    model.rewind_points.clear();
    model.pending_composer_prefill = None;
    model.last_probe_result = None;
    model.last_approver_test = None;
    model.branch_pending = false;
    model.branch_error = None;
    model.git_action_pending = false;
    model.git_action_error = None;
    model.loaded_git_diff = None;
    model.loaded_git_diff_staged = None;
    model.git_diff_loading = false;
    model.git_diff_error = None;
    model.review_submitting = false;
    model.review_error = None;
    model.last_pr_result = None;
    model.bg_jobs.clear();
    model.bg_job_output = None;
    model.session_busy_error = None;
    model.config_error = None;
    model.last_error = None;
    model.bridge_closed = false;
    model.revisions.bump_all();

    effects.full_list_reset = true;
    effects.items_changed_from = Some(0);
    effects.needs_scroll_bump = true;
    effects.streaming_changed = true;
    effects.tab_meta_changed = true;
    effects.refresh_status = true;
    effects.refresh_changes = true;
    effects.refresh_rewind_points = true;
    if !input.provider_ready {
        effects.open_auth_modal = true;
    }
}

fn on_stream_batch(
    model: &mut SessionModel,
    turn_id: TurnId,
    text_delta: &str,
    thinking_delta: &str,
    now_ms: i64,
    effects: &mut ReducerEffects,
) {
    if text_delta.is_empty() && thinking_delta.is_empty() {
        return;
    }
    model.retry_banner = None;
    model.active_turn_id = Some(turn_id);
    model.streaming.turn_id = Some(turn_id);
    if model.streaming.started_at_ms.is_none() {
        model.streaming.started_at_ms = Some(now_ms);
    }
    let prev_busy = model.is_busy;
    model.is_busy = true;
    if !thinking_delta.is_empty() {
        model.streaming.thinking.push_str(thinking_delta);
    }
    if !text_delta.is_empty() {
        model.streaming.text.push_str(text_delta);
    }
    let prev_status = model.tab_status;
    model.recompute_tab_status();
    if model.tab_status != prev_status || !prev_busy {
        model.revisions.bump_header();
        model.revisions.bump_sidebar_meta();
        model.revisions.bump_composer();
        effects.tab_meta_changed = true;
    }
    model.revisions.bump_streaming();
    effects.streaming_changed = true;
    effects.needs_scroll_bump = true;
}

fn on_status_updated(
    model: &mut SessionModel,
    status: SessionStatus,
    effects: &mut ReducerEffects,
) {
    model.session_id = Some(status.session_id);
    if status.title.is_some() {
        model.title.clone_from(&status.title);
    }
    if !status.model.is_empty() {
        model.model_id.clone_from(&status.model);
    }
    if let Some(provider) = &status.provider {
        model.provider_id.clone_from(provider);
    }
    model.head_entry_id = status.head_entry_id;
    model.policy_mode = status.policy_mode;
    model.thinking = status.thinking.clone();
    model.cumulative_usage = status.cumulative_usage;
    model.refresh_pricing_from_catalog();
    model.estimated_cost_usd = model
        .pricing
        .map(|p| p.estimate_cost_usd(status.cumulative_usage));
    model.todos.clone_from(&status.todos);
    model.status = Some(status);
    model.revisions.bump_context();
    model.revisions.bump_composer();
    model.revisions.bump_header();
    model.revisions.bump_sidebar_meta();
    effects.tab_meta_changed = true;
}

#[allow(clippy::too_many_lines)]
fn apply_agent_event(
    model: &mut SessionModel,
    event: AgentEvent,
    now_ms: i64,
    effects: &mut ReducerEffects,
) {
    match event {
        AgentEvent::SessionReady {
            session_id,
            head_entry_id,
        } => {
            model.session_id = Some(session_id);
            model.head_entry_id = head_entry_id;
            model.revisions.bump_header();
            model.revisions.bump_sidebar_meta();
            effects.tab_meta_changed = true;
        }
        AgentEvent::TurnStarted { turn_id } => {
            model.active_turn_id = Some(turn_id);
            model.is_busy = true;
            model.review_submitting = false;
            model.turn_mutated_files = false;
            model.retry_banner = None;
            model.last_error = None;
            model.tool_progress_tails.clear();
            model.tool_started_ms.clear();
            model.streaming = StreamingDraft {
                turn_id: Some(turn_id),
                thinking: String::new(),
                text: String::new(),
                active_tools: Vec::new(),
                started_at_ms: Some(now_ms),
            };
            model.step_items_watermark = model.items.len();
            model.recompute_tab_status();
            model.revisions.bump_streaming();
            model.revisions.bump_header();
            model.revisions.bump_sidebar_meta();
            model.revisions.bump_composer();
            model.revisions.bump_git();
            effects.streaming_changed = true;
            effects.needs_scroll_bump = true;
            effects.tab_meta_changed = true;
        }
        AgentEvent::ModelTextDelta { turn_id, delta } => {
            on_stream_batch(model, turn_id, &delta, "", now_ms, effects);
        }
        AgentEvent::ModelThinkingDelta { turn_id, delta } => {
            on_stream_batch(model, turn_id, "", &delta, now_ms, effects);
        }
        AgentEvent::ModelToolCallDelta {
            turn_id,
            call_id,
            name,
            args_delta,
        } => {
            on_model_tool_call_delta(model, turn_id, call_id, name, &args_delta, now_ms, effects);
        }
        AgentEvent::ModelToolCallDropped { call_id, .. } => {
            let before = model.streaming.active_tools.len();
            model
                .streaming
                .active_tools
                .retain(|card| card.call_id != call_id);
            model.tool_progress_tails.remove(&call_id);
            model.tool_started_ms.remove(&call_id);
            if model.streaming.active_tools.len() != before {
                model.revisions.bump_streaming();
                effects.streaming_changed = true;
            }
        }
        AgentEvent::StepRetry {
            attempt,
            max_attempts,
            reason,
            delay_ms,
            ..
        } => {
            model.rollback_uncommitted_step(effects);
            let secs = format_delay_secs(delay_ms);
            model.retry_banner = Some(format!(
                "Retrying step ({attempt}/{max_attempts}) in {secs}s: {reason}"
            ));
            model.revisions.bump_streaming();
            effects.needs_scroll_bump = true;
        }
        AgentEvent::ModelStepReset { reason, .. } => {
            model.rollback_uncommitted_step(effects);
            model.retry_banner = Some(format!("Step reset ({reason}) — discarded partial output"));
            model.revisions.bump_streaming();
            effects.needs_scroll_bump = true;
        }
        AgentEvent::ApprovalRequested {
            turn_id,
            call_id,
            tool_name,
            input,
            capability,
            reason,
            options,
        } => {
            on_approval_requested(
                model,
                ApprovalRequestedInput {
                    turn_id,
                    call_id,
                    tool_name,
                    input,
                    capability,
                    reason,
                    options,
                },
                effects,
            );
        }
        AgentEvent::UserQuestionRequested {
            turn_id,
            call_id,
            request,
        } => {
            on_user_question_requested(model, turn_id, call_id, request, effects);
        }
        AgentEvent::TodoListUpdated { items } => {
            model.todos = items;
            model.revisions.bump_context();
            model.revisions.bump_composer();
        }
        AgentEvent::ToolStarted {
            turn_id,
            call_id,
            tool_name,
            input,
        } => {
            on_tool_started(model, turn_id, call_id, tool_name, input, now_ms, effects);
        }
        AgentEvent::ToolProgress {
            call_id, message, ..
        } => {
            on_tool_progress(model, &call_id, &message, effects);
        }
        AgentEvent::ToolFinished {
            turn_id,
            call_id,
            tool_name,
            is_error,
            output_preview,
            output,
            spill_path,
            original_output_bytes,
        } => {
            on_tool_finished(
                model,
                ToolFinishedInput {
                    turn_id,
                    call_id,
                    tool_name,
                    is_error,
                    output_preview,
                    output,
                    spill_path,
                    original_output_bytes,
                    now_ms,
                },
                effects,
            );
        }
        AgentEvent::TurnCompleted {
            turn_id,
            usage,
            stop_reason,
        } => {
            on_turn_completed(model, turn_id, usage, stop_reason, now_ms, effects);
        }
        AgentEvent::ContextCompacted {
            checkpoint_id,
            estimated_tokens,
            ..
        } => {
            model.compacting = false;
            let idx = model.items.len();
            let id = model.alloc_item_id();
            model.items.push(DesktopTranscriptItem::CompactionDivider {
                id,
                checkpoint_id,
                estimated_tokens,
                summary_preview: None,
            });
            model.step_items_watermark = model.items.len();
            model.revisions.bump_transcript();
            model.revisions.bump_context();
            model.revisions.bump_composer();
            effects.record_item_change(idx);
            effects.refresh_status = true;
            effects.needs_scroll_bump = true;
        }
        AgentEvent::ContextPruned {
            pruned_count,
            saved_bytes,
            ..
        } => {
            let kb = saved_bytes / 1024;
            model.push_system_notice(
                format!("Pruned {pruned_count} stale tool output(s) (~{kb} KB freed)"),
                false,
                effects,
            );
            model.revisions.bump_context();
            effects.refresh_status = true;
        }
        AgentEvent::SessionForked { new_head_id, .. } => {
            model.head_entry_id = Some(new_head_id);
            model.push_system_notice(
                format!("Forked active branch head -> {new_head_id}"),
                false,
                effects,
            );
            model.revisions.bump_header();
            effects.refresh_status = true;
            effects.refresh_changes = true;
            effects.refresh_rewind_points = true;
        }
        AgentEvent::PolicyModeChanged { current, .. } => {
            model.policy_mode = current;
            model.config_error = None;
            model.revisions.bump_header();
            model.revisions.bump_composer();
            model.revisions.bump_changes();
            effects.tab_meta_changed = true;
        }
        AgentEvent::ThinkingChanged { thinking } => {
            model.thinking = thinking;
            model.config_error = None;
            model.revisions.bump_header();
            model.revisions.bump_composer();
            model.revisions.bump_modals();
            effects.tab_meta_changed = true;
        }
        AgentEvent::ModelChanged { previous, current } => {
            model.config_error = None;
            if previous != current {
                model.pricing = None;
                model.estimated_cost_usd = None;
            }
            if let Some((pid, mid)) = current.split_once('/')
                && !pid.is_empty()
                && !mid.is_empty()
                && model
                    .catalog_models
                    .iter()
                    .any(|m| m.provider_id == pid && m.model_id == mid)
            {
                pid.clone_into(&mut model.provider_id);
                mid.clone_into(&mut model.model_id);
            } else {
                model.model_id.clone_from(&current);
            }
            model.refresh_pricing_from_catalog();
            model.revisions.bump_header();
            model.revisions.bump_composer();
            model.revisions.bump_context();
            model.revisions.bump_modals();
            effects.tab_meta_changed = true;
            effects.refresh_status = true;
        }
        AgentEvent::SessionRenamed { title } => {
            model.title = Some(title);
            model.revisions.bump_header();
            model.revisions.bump_sidebar_meta();
            effects.tab_meta_changed = true;
        }
        AgentEvent::ApprovalReviewed {
            tool_name, review, ..
        } => {
            model.push_system_notice(format!("{tool_name} · {review}"), false, effects);
        }
        AgentEvent::Error {
            code,
            message,
            recoverable,
            ..
        } => {
            model.last_error = Some(message.clone());
            model.error_seq = model.error_seq.wrapping_add(1);
            if !recoverable {
                model.flush_streaming_buffers(effects);
                model.finalize_inflight_tools("Turn aborted due to error", effects);
                model.streaming = StreamingDraft::default();
                model.active_turn_id = None;
                model.is_busy = false;
                model.review_submitting = false;
                model.turn_mutated_files = false;
                model.retry_banner = None;
                model.pending_approval = None;
                model.approval_queue.clear();
                model.pending_question = None;
                model.question_queue.clear();
                model.tool_progress_tails.clear();
                model.tool_started_ms.clear();
                model.tab_status = TabStatus::Error;
                model.revisions.bump_streaming();
                model.revisions.bump_header();
                model.revisions.bump_sidebar_meta();
                model.revisions.bump_composer();
                model.revisions.bump_approval();
                model.revisions.bump_question();
                model.revisions.bump_git();
                effects.streaming_changed = true;
                effects.tab_meta_changed = true;
                effects.notify_user = Some(DesktopNotice {
                    title: format!("Session Error ({code:?})"),
                    body: message.clone(),
                    is_error: true,
                });
            }
            model.push_system_notice(format!("[error:{code:?}] {message}"), true, effects);
        }
        _ => {}
    }
}

/// Fast O(N) check verifying whether `raw` is a syntactically balanced JSON object (`{...}`),
/// avoiding repeated `serde_json::from_str` attempts on nested closing braces during streaming.
fn json_object_braces_balanced(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return false;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut saw_open = false;
    for b in trimmed.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                saw_open = true;
                depth += 1;
            }
            b'}' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    saw_open && depth == 0 && !in_string
}

fn try_parse_streaming_args(card: &mut ToolCardState, args_delta: &str) {
    if card.input.is_some()
        || card.raw_args.len() > 32 * 1024
        || !args_delta.contains('}')
        || !json_object_braces_balanced(&card.raw_args)
    {
        return;
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(&card.raw_args) {
        card.summary_target = format_tool_target(&card.tool_name, Some(&parsed));
        card.input = Some(parsed);
    }
}

fn on_model_tool_call_delta(
    model: &mut SessionModel,
    turn_id: TurnId,
    call_id: ToolCallId,
    name: Option<String>,
    args_delta: &str,
    now_ms: i64,
    effects: &mut ReducerEffects,
) {
    model.retry_banner = None;
    model.active_turn_id = Some(turn_id);
    model.streaming.turn_id = Some(turn_id);
    if model.streaming.started_at_ms.is_none() {
        model.streaming.started_at_ms = Some(now_ms);
    }
    let prev_busy = model.is_busy;
    model.is_busy = true;

    if let Some(existing) = model
        .streaming
        .active_tools
        .iter_mut()
        .find(|c| c.call_id == call_id)
    {
        if existing.tool_name.is_empty()
            && let Some(tool_name) = name
        {
            existing.tool_name = tool_name;
        }
        if !args_delta.is_empty() {
            existing.raw_args.push_str(args_delta);
            try_parse_streaming_args(existing, args_delta);
        }
    } else {
        let item_id = model.alloc_item_id();
        let mut card =
            ToolCardState::new_streaming(item_id, turn_id, call_id, name.unwrap_or_default());
        if !args_delta.is_empty() {
            card.raw_args.push_str(args_delta);
            try_parse_streaming_args(&mut card, args_delta);
        }
        model.streaming.active_tools.push(card);
    }

    let prev_status = model.tab_status;
    model.recompute_tab_status();
    if model.tab_status != prev_status || !prev_busy {
        model.revisions.bump_header();
        model.revisions.bump_sidebar_meta();
        model.revisions.bump_composer();
        effects.tab_meta_changed = true;
    }
    model.revisions.bump_streaming();
    effects.streaming_changed = true;
    effects.needs_scroll_bump = true;
}

struct ApprovalRequestedInput {
    turn_id: TurnId,
    call_id: ToolCallId,
    tool_name: String,
    input: Value,
    capability: CapabilityKind,
    reason: String,
    options: ApprovalOptions,
}

#[allow(clippy::too_many_lines)]
fn on_approval_requested(
    model: &mut SessionModel,
    req: ApprovalRequestedInput,
    effects: &mut ReducerEffects,
) {
    model.flush_streaming_buffers(effects);
    model.step_items_watermark = model.items.len();

    let summary_target = format_tool_target(&req.tool_name, Some(&req.input));
    let header_body = format_tool_header(&req.tool_name, Some(&req.input));
    let streamed = model.take_streaming_tool(&req.call_id);
    if streamed.is_some() {
        effects.streaming_changed = true;
    }

    if let Some(idx) = model.find_tool_card_index(&req.call_id) {
        if let DesktopTranscriptItem::ToolCall(card) = &mut model.items[idx] {
            card.status = ToolStatus::PendingApproval;
            card.tool_name.clone_from(&req.tool_name);
            card.input = Some(req.input.clone());
            card.summary_target = summary_target;
        }
        effects.record_item_change(idx);
    } else {
        let item_id = streamed
            .as_ref()
            .map_or_else(|| model.alloc_item_id(), |c| c.item_id);
        let raw_args = streamed.map_or_else(String::new, |c| c.raw_args);
        let card = ToolCardState {
            item_id,
            call_id: req.call_id.clone(),
            turn_id: req.turn_id,
            tool_name: req.tool_name.clone(),
            status: ToolStatus::PendingApproval,
            input: Some(req.input.clone()),
            raw_args,
            summary_target,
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
        };
        let idx = model.items.len();
        model
            .items
            .push(DesktopTranscriptItem::ToolCall(Box::new(card)));
        model.step_items_watermark = model.items.len();
        effects.record_item_change(idx);
    }

    let sandbox_retry = req.reason.starts_with("[SANDBOX RETRY]");
    let outside_sandbox = req.reason.contains("[OUTSIDE SANDBOX]")
        || req
            .input
            .get("bypass_sandbox")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || medal_core::has_sandbox_overrides(&req.input);

    let view = PendingApprovalView {
        turn_id: req.turn_id,
        call_id: req.call_id,
        tool_name: req.tool_name,
        input: req.input,
        capability: req.capability,
        reason: req.reason,
        options: req.options,
        outside_sandbox,
        sandbox_retry,
    };

    let already_queued = model
        .pending_approval
        .as_ref()
        .is_some_and(|p| p.call_id == view.call_id)
        || model
            .approval_queue
            .iter()
            .any(|q| q.call_id == view.call_id);
    if !already_queued {
        if model.pending_approval.is_none() {
            model.pending_approval = Some(view);
        } else {
            model.approval_queue.push_back(view);
        }
    }
    model.is_busy = true;
    model.recompute_tab_status();
    model.revisions.bump_transcript();
    model.revisions.bump_streaming();
    model.revisions.bump_approval();
    model.revisions.bump_header();
    model.revisions.bump_sidebar_meta();
    effects.tab_meta_changed = true;
    effects.needs_scroll_bump = true;
    effects.notify_user = Some(DesktopNotice {
        title: if outside_sandbox {
            "Outside-Sandbox Approval Required".to_owned()
        } else if sandbox_retry {
            "Sandbox Retry Approval Required".to_owned()
        } else {
            "Approval Required".to_owned()
        },
        body: header_body,
        is_error: false,
    });
}

fn on_user_question_requested(
    model: &mut SessionModel,
    turn_id: TurnId,
    call_id: ToolCallId,
    request: UserQuestionRequest,
    effects: &mut ReducerEffects,
) {
    model.flush_streaming_buffers(effects);
    model.step_items_watermark = model.items.len();

    let streamed = model.take_streaming_tool(&call_id);
    if streamed.is_some() {
        effects.streaming_changed = true;
    }

    let question_preview = collapse_whitespace_preview(&request.question, 80);
    if let Some(idx) = model.find_tool_card_index(&call_id) {
        if let DesktopTranscriptItem::ToolCall(card) = &mut model.items[idx] {
            card.status = ToolStatus::Running;
            if card.summary_target.is_none() && !question_preview.is_empty() {
                card.summary_target = Some(question_preview.clone());
            }
        }
        effects.record_item_change(idx);
    } else {
        let item_id = streamed
            .as_ref()
            .map_or_else(|| model.alloc_item_id(), |c| c.item_id);
        let raw_args = streamed.map_or_else(String::new, |c| c.raw_args);
        let card = ToolCardState {
            item_id,
            call_id: call_id.clone(),
            turn_id,
            tool_name: "ask_user".to_owned(),
            status: ToolStatus::Running,
            input: None,
            raw_args,
            summary_target: (!question_preview.is_empty()).then_some(question_preview.clone()),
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
        };
        let idx = model.items.len();
        model
            .items
            .push(DesktopTranscriptItem::ToolCall(Box::new(card)));
        model.step_items_watermark = model.items.len();
        effects.record_item_change(idx);
    }

    let view = PendingQuestionView {
        turn_id,
        call_id,
        request,
    };
    let already_queued = model
        .pending_question
        .as_ref()
        .is_some_and(|p| p.call_id == view.call_id)
        || model
            .question_queue
            .iter()
            .any(|q| q.call_id == view.call_id);
    if !already_queued {
        if model.pending_question.is_none() {
            model.pending_question = Some(view);
        } else {
            model.question_queue.push_back(view);
        }
    }
    model.is_busy = true;
    model.recompute_tab_status();
    model.revisions.bump_transcript();
    model.revisions.bump_streaming();
    model.revisions.bump_question();
    model.revisions.bump_header();
    model.revisions.bump_sidebar_meta();
    effects.tab_meta_changed = true;
    effects.needs_scroll_bump = true;
    effects.notify_user = Some(DesktopNotice {
        title: "Input Requested".to_owned(),
        body: question_preview,
        is_error: false,
    });
}

fn on_tool_started(
    model: &mut SessionModel,
    turn_id: TurnId,
    call_id: ToolCallId,
    tool_name: String,
    input: Option<Value>,
    now_ms: i64,
    effects: &mut ReducerEffects,
) {
    model.retry_banner = None;
    model.is_busy = true;
    model.flush_streaming_buffers(effects);
    model.step_items_watermark = model.items.len();

    let _ = model.clear_pending_approval(Some(&call_id));
    model.tool_started_ms.insert(call_id.clone(), now_ms);

    let streamed = model.take_streaming_tool(&call_id);
    if streamed.is_some() {
        effects.streaming_changed = true;
    }

    let summary_target = format_tool_target(&tool_name, input.as_ref())
        .or_else(|| streamed.as_ref().and_then(|c| c.summary_target.clone()));

    if let Some(idx) = model.find_tool_card_index(&call_id) {
        if let DesktopTranscriptItem::ToolCall(card) = &mut model.items[idx] {
            card.status = ToolStatus::Running;
            card.tool_name = tool_name;
            if input.is_some() {
                card.input = input;
                card.raw_args.clear();
            }
            if summary_target.is_some() {
                card.summary_target = summary_target;
            }
        }
        effects.record_item_change(idx);
    } else {
        let item_id = streamed
            .as_ref()
            .map_or_else(|| model.alloc_item_id(), |c| c.item_id);
        let raw_args = if input.is_some() {
            String::new()
        } else {
            streamed.map_or_else(String::new, |c| c.raw_args)
        };
        let card = ToolCardState {
            item_id,
            call_id,
            turn_id,
            tool_name,
            status: ToolStatus::Running,
            input,
            raw_args,
            summary_target,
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
        };
        let idx = model.items.len();
        model
            .items
            .push(DesktopTranscriptItem::ToolCall(Box::new(card)));
        model.step_items_watermark = model.items.len();
        effects.record_item_change(idx);
    }

    let prev_status = model.tab_status;
    model.recompute_tab_status();
    model.revisions.bump_transcript();
    if effects.streaming_changed {
        model.revisions.bump_streaming();
    }
    if model.tab_status != prev_status {
        model.revisions.bump_header();
        model.revisions.bump_sidebar_meta();
        effects.tab_meta_changed = true;
    }
    effects.needs_scroll_bump = true;
}

fn format_progress_tail_in_place(
    slot: &mut Option<String>,
    tail: &VecDeque<String>,
    appended_slice: &[&str],
    evicted: bool,
) {
    if !evicted && let Some(buf) = slot.as_mut() {
        for line in appended_slice {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
        return;
    }
    let total_len: usize = tail
        .iter()
        .map(String::len)
        .sum::<usize>()
        .saturating_add(tail.len().saturating_sub(1));
    let mut joined = String::with_capacity(total_len);
    for (idx, line) in tail.iter().enumerate() {
        if idx > 0 {
            joined.push('\n');
        }
        joined.push_str(line);
    }
    *slot = Some(joined);
}

fn on_tool_progress(
    model: &mut SessionModel,
    call_id: &ToolCallId,
    message: &str,
    effects: &mut ReducerEffects,
) {
    let existing_idx = model.find_tool_card_index(call_id);
    let tail = model
        .tool_progress_tails
        .entry(call_id.clone())
        .or_default();

    let mut evicted = false;
    let mut added_count = 0usize;
    for raw_line in message.lines() {
        let trimmed = raw_line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if tail.len() >= MAX_TOOL_PROGRESS_LINES {
            let _ = tail.pop_front();
            evicted = true;
        }
        let (bounded, _) =
            medal_protocol::truncate_utf8_prefix(trimmed, MAX_TOOL_PROGRESS_LINE_BYTES);
        tail.push_back(bounded.to_owned());
        added_count += 1;
    }

    if added_count == 0 {
        return;
    }

    let appended_len = added_count.min(tail.len());
    let start_idx = tail.len().saturating_sub(appended_len);
    let appended_refs: Vec<&str> = tail.iter().skip(start_idx).map(String::as_str).collect();

    if let Some(idx) = existing_idx {
        if let DesktopTranscriptItem::ToolCall(card) = &mut model.items[idx] {
            if card.status == ToolStatus::PendingApproval {
                card.status = ToolStatus::Running;
            }
            format_progress_tail_in_place(
                &mut card.progress_message,
                tail,
                &appended_refs,
                evicted,
            );
        }
        model.revisions.bump_transcript();
        effects.record_item_change(idx);
        effects.needs_scroll_bump = true;
    } else if let Some(card) = model
        .streaming
        .active_tools
        .iter_mut()
        .find(|c| c.call_id == *call_id)
    {
        format_progress_tail_in_place(&mut card.progress_message, tail, &appended_refs, evicted);
        model.revisions.bump_streaming();
        effects.streaming_changed = true;
        effects.needs_scroll_bump = true;
    }
}

fn is_file_mutating_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "write_file" | "edit_file" | "multi_edit" | "apply_patch" | "shell_exec"
    )
}

struct ToolFinishedInput {
    turn_id: TurnId,
    call_id: ToolCallId,
    tool_name: String,
    is_error: bool,
    output_preview: String,
    output: Option<String>,
    spill_path: Option<String>,
    original_output_bytes: Option<usize>,
    now_ms: i64,
}

#[allow(clippy::too_many_lines)]
fn on_tool_finished(
    model: &mut SessionModel,
    fin: ToolFinishedInput,
    effects: &mut ReducerEffects,
) {
    model.flush_streaming_buffers(effects);

    let streamed = model.take_streaming_tool(&fin.call_id);
    if streamed.is_some() {
        effects.streaming_changed = true;
    }

    model.tool_progress_tails.remove(&fin.call_id);
    if let Some(started_ms) = model.tool_started_ms.remove(&fin.call_id)
        && let Ok(dur) = u64::try_from(fin.now_ms.saturating_sub(started_ms))
    {
        model.tool_durations_ms.insert(fin.call_id.clone(), dur);
    }

    let _ = model.clear_pending_approval(Some(&fin.call_id));
    let _ = model.clear_pending_question(Some(&fin.call_id));

    let diff_source = fin.output.as_deref().unwrap_or(&fin.output_preview);
    let (diff_text, added_lines, removed_lines) = extract_unified_diff(diff_source)
        .map_or((None, 0, 0), |(diff, added, removed)| {
            (Some(diff), added, removed)
        });
    let has_diff = diff_text.is_some();
    if !fin.is_error && is_file_mutating_tool(&fin.tool_name) {
        model.turn_mutated_files = true;
    }

    let status = if fin.is_error {
        ToolStatus::Failed
    } else {
        ToolStatus::Succeeded
    };
    let preview = (!fin.output_preview.trim().is_empty()).then_some(fin.output_preview);
    // Avoid retaining duplicate full diff strings in both `output` and `diff_text`.
    let deduplicated_output = if has_diff { None } else { fin.output };

    if let Some(idx) = model.find_tool_card_index(&fin.call_id) {
        if let DesktopTranscriptItem::ToolCall(card) = &mut model.items[idx] {
            card.status = status;
            card.tool_name = fin.tool_name;
            card.is_error = fin.is_error;
            card.input = trim_settled_tool_input(card.input.take(), has_diff);
            card.raw_args.clear();
            card.output_preview = preview;
            card.output = deduplicated_output;
            card.diff_text = diff_text;
            card.added_lines = added_lines;
            card.removed_lines = removed_lines;
            card.spill_path = fin.spill_path;
            card.original_output_bytes = fin.original_output_bytes;
            card.progress_message = None;
        }
        effects.record_item_change(idx);
    } else {
        let item_id = streamed
            .as_ref()
            .map_or_else(|| model.alloc_item_id(), |c| c.item_id);
        let (input, raw_args, summary_target) = match streamed {
            Some(c) => (
                trim_settled_tool_input(c.input, has_diff),
                String::new(),
                c.summary_target
                    .or_else(|| format_tool_target(&fin.tool_name, None)),
            ),
            None => (
                None,
                String::new(),
                format_tool_target(&fin.tool_name, None),
            ),
        };
        let card = ToolCardState {
            item_id,
            call_id: fin.call_id,
            turn_id: fin.turn_id,
            tool_name: fin.tool_name,
            status,
            input,
            raw_args,
            summary_target,
            progress_message: None,
            output_preview: preview,
            output: deduplicated_output,
            diff_text,
            added_lines,
            removed_lines,
            spill_path: fin.spill_path,
            original_output_bytes: fin.original_output_bytes,
            expanded: false,
            is_error: fin.is_error,
        };
        let idx = model.items.len();
        model
            .items
            .push(DesktopTranscriptItem::ToolCall(Box::new(card)));
        effects.record_item_change(idx);
    }

    model.step_items_watermark = model.items.len();
    model.revisions.bump_transcript();
    if effects.streaming_changed {
        model.revisions.bump_streaming();
    }
    let prev_status = model.tab_status;
    model.recompute_tab_status();
    if model.tab_status != prev_status {
        model.revisions.bump_header();
        model.revisions.bump_sidebar_meta();
        effects.tab_meta_changed = true;
    }
    effects.needs_scroll_bump = true;
}

fn on_turn_completed(
    model: &mut SessionModel,
    turn_id: TurnId,
    usage: TokenUsage,
    stop_reason: StopReason,
    now_ms: i64,
    effects: &mut ReducerEffects,
) {
    model.flush_streaming_buffers(effects);
    let cancel_reason = if stop_reason == StopReason::Cancelled {
        "Cancelled"
    } else {
        "Turn ended before tool completed"
    };
    model.finalize_inflight_tools(cancel_reason, effects);

    let duration_ms = model
        .streaming
        .started_at_ms
        .and_then(|start| u64::try_from(now_ms.saturating_sub(start)).ok());

    let should_reindex = model.turn_mutated_files;
    model.turn_mutated_files = false;
    model.streaming = StreamingDraft::default();
    model.active_turn_id = None;
    model.is_busy = false;
    model.review_submitting = false;
    model.retry_banner = None;
    model.pending_approval = None;
    model.approval_queue.clear();
    model.pending_question = None;
    model.question_queue.clear();
    model.tool_progress_tails.clear();
    model.tool_started_ms.clear();

    model.cumulative_usage.accumulate(&usage);
    let turn_cost = model.pricing.map(|p| p.estimate_cost_usd(usage));
    model.estimated_cost_usd = model
        .pricing
        .map(|p| p.estimate_cost_usd(model.cumulative_usage));

    let idx = model.items.len();
    let id = model.alloc_item_id();
    model.items.push(DesktopTranscriptItem::TurnFooter {
        id,
        turn_id,
        usage,
        stop_reason,
        duration_ms,
        estimated_cost_usd: turn_cost,
    });
    model.step_items_watermark = model.items.len();

    model.tab_status = if stop_reason == StopReason::Failed {
        TabStatus::Error
    } else {
        TabStatus::Idle
    };

    model.revisions.bump_transcript();
    model.revisions.bump_streaming();
    model.revisions.bump_header();
    model.revisions.bump_sidebar_meta();
    model.revisions.bump_composer();
    model.revisions.bump_context();
    model.revisions.bump_approval();
    model.revisions.bump_question();
    model.revisions.bump_git();

    effects.record_item_change(idx);
    effects.streaming_changed = true;
    effects.needs_scroll_bump = true;
    effects.refresh_changes = true;
    effects.refresh_status = true;
    effects.refresh_rewind_points = true;
    effects.refresh_workspace_index = should_reindex;
    effects.tab_meta_changed = true;

    let (title, is_error) = match stop_reason {
        StopReason::Failed => ("Turn Failed".to_owned(), true),
        StopReason::Cancelled => ("Turn Cancelled".to_owned(), false),
        _ => ("Turn Complete".to_owned(), false),
    };
    let body = format!(
        "{} · {} tokens",
        model.display_title(),
        usage.total_tokens()
    );
    effects.notify_user = Some(DesktopNotice {
        title,
        body,
        is_error,
    });
}

fn format_delay_secs(delay_ms: u64) -> String {
    let tenths = delay_ms / 100;
    format!("{}.{}", tenths / 10, tenths % 10)
}

pub(crate) fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use medal_core::{
        ContextBreakdown, ContextBudget, PolicyAction, PolicyRule, TokenEstimateSource,
    };
    use medal_protocol::policy::{ApprovalKind, ReviewAudit, ReviewOutcome};
    use medal_protocol::{
        ApprovalDecision, ApprovalId, ApprovalOptions, ContentBlock, EntryId, ErrorCode,
        ReasoningEffort, TodoStatus, UserQuestionOption, WireProtocol,
    };
    use serde_json::json;

    use super::*;
    use crate::runtime::protocol::{ChangeRowView, ChangeStatusView};

    fn test_pricing() -> ModelPricing {
        ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cache_read_per_mtok: Some(0.3),
            cache_write_per_mtok: Some(3.75),
        }
    }

    fn open_test_session(provider_ready: bool) -> (SessionModel, ReducerEffects) {
        let mut model = SessionModel::new(PathBuf::from("/tmp/medal-repo"));
        let root = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/medal-repo".to_owned()),
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            1_100,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("Initial task")],
            },
        );
        let effects = apply_bridge_event_at(
            &mut model,
            BridgeEvent::SessionOpened {
                session_id: SessionId::new(),
                workspace_root: PathBuf::from("/tmp/medal-repo"),
                git_branch: Some("main".to_owned()),
                model_id: "claude-sonnet-4".to_owned(),
                provider_id: "anthropic".to_owned(),
                policy_mode: PolicyMode::Standard,
                thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
                sandbox_enabled: true,
                provider_ready,
                entries: vec![root, u1],
                pricing: Some(test_pricing()),
                warnings: vec!["Heads up: custom hook loaded".to_owned()],
            },
            2_000,
        );
        (model, effects)
    }

    #[test]
    fn session_opened_hydrates_and_signals_auth_when_unready() {
        let (model, effects) = open_test_session(false);
        assert!(effects.full_list_reset);
        assert_eq!(effects.items_changed_from, Some(0));
        assert!(effects.open_auth_modal);
        assert!(effects.refresh_status);
        assert!(effects.refresh_changes);
        assert!(effects.refresh_rewind_points);
        assert_eq!(model.git_branch.as_deref(), Some("main"));
        assert_eq!(model.title.as_deref(), Some("Initial task"));
        assert_eq!(model.items.len(), 2); // UserMessage + warning SystemNotice
        assert!(!model.provider_ready);
        assert_eq!(model.tab_status, TabStatus::Idle);

        let (ready_model, ready_effects) = open_test_session(true);
        assert!(ready_model.provider_ready);
        assert!(!ready_effects.open_auth_modal);
    }

    #[test]
    fn step_retry_discards_uncommitted_step_without_losing_committed_step() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let step1_call = ToolCallId::new("call_committed").unwrap();
        let aborted_call = ToolCallId::new("call_aborted").unwrap();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            10_000,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "Step 1 prose.".to_owned(),
                thinking_delta: "Step 1 thought.".to_owned(),
            },
            10_100,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: step1_call.clone(),
                tool_name: "read_file".to_owned(),
                input: Some(json!({"path": "Cargo.toml"})),
            }),
            10_200,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: step1_call,
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "ok".to_owned(),
                output: Some("[package]".to_owned()),
                spill_path: None,
                original_output_bytes: None,
            }),
            10_350,
        );
        let committed_len = model.items.len();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "ABORTED PARTIAL TEXT".to_owned(),
                thinking_delta: "ABORTED PARTIAL THINKING".to_owned(),
            },
            10_400,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelToolCallDelta {
                turn_id,
                call_id: aborted_call,
                name: Some("edit_file".to_owned()),
                args_delta: "{\"path\":\"broken".to_owned(),
            }),
            10_450,
        );
        assert!(!model.streaming.is_empty());

        let retry_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::StepRetry {
                turn_id,
                attempt: 1,
                max_attempts: 3,
                reason: "stream reset".to_owned(),
                delay_ms: 1_500,
            }),
            10_500,
        );
        assert!(retry_fx.streaming_changed);
        assert!(model.streaming.is_empty());
        assert_eq!(model.items.len(), committed_len);
        assert!(
            model
                .retry_banner
                .as_deref()
                .is_some_and(|b| b.contains("1/3") && b.contains("1.5s"))
        );
        assert!(model.items.iter().any(|i| matches!(
            i,
            DesktopTranscriptItem::AssistantText { markdown, .. } if markdown == "Step 1 prose."
        )));
    }

    #[test]
    fn model_step_reset_discards_partial_output_and_clean_completion_has_no_duplicates() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            10_000,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "RESET ME".to_owned(),
                thinking_delta: "DISCARD THOUGHT".to_owned(),
            },
            10_100,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelStepReset {
                turn_id,
                reason: "wall-clock budget".to_owned(),
            }),
            10_200,
        );
        assert!(model.streaming.is_empty());
        assert!(
            model
                .retry_banner
                .as_deref()
                .is_some_and(|b| b.contains("wall-clock budget"))
        );

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "Clean final answer.".to_owned(),
                thinking_delta: "Clean final thought.".to_owned(),
            },
            10_500,
        );
        assert!(model.retry_banner.is_none());

        let done_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnCompleted {
                turn_id,
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 200,
                    cache_read_tokens: 500,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            }),
            11_000,
        );

        assert!(done_fx.refresh_changes && done_fx.refresh_status);
        assert!(done_fx.notify_user.is_some());
        assert!(!model.is_busy);

        for item in &model.items {
            let rendered = format!("{item:?}");
            assert!(!rendered.contains("RESET ME"));
            assert!(!rendered.contains("DISCARD THOUGHT"));
        }
        assert!(model.items.iter().any(|i| matches!(
            i,
            DesktopTranscriptItem::AssistantText { markdown, .. } if markdown == "Clean final answer."
        )));
        assert!(matches!(
            model.items.last(),
            Some(DesktopTranscriptItem::TurnFooter {
                duration_ms: Some(1_000),
                estimated_cost_usd: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn model_tool_call_dropped_removes_only_truncated_call() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let keep_id = ToolCallId::new("call_keep").unwrap();
        let drop_id = ToolCallId::new("call_drop").unwrap();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_000,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelToolCallDelta {
                turn_id,
                call_id: keep_id.clone(),
                name: Some("read_file".to_owned()),
                args_delta: "{\"path\":\"src/lib.rs\"}".to_owned(),
            }),
            1_010,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelToolCallDelta {
                turn_id,
                call_id: drop_id.clone(),
                name: Some("edit_file".to_owned()),
                args_delta: "{\"path\":\"trunc".to_owned(),
            }),
            1_020,
        );
        assert_eq!(model.streaming.active_tools.len(), 2);
        assert_eq!(
            model.streaming.active_tools[0].summary_target.as_deref(),
            Some("src/lib.rs")
        );

        let fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelToolCallDropped {
                turn_id,
                call_id: drop_id,
            }),
            1_030,
        );
        assert!(fx.streaming_changed);
        assert_eq!(model.streaming.active_tools.len(), 1);
        assert_eq!(model.streaming.active_tools[0].call_id, keep_id);
    }

    #[test]
    fn tool_progress_bounds_tail_to_20_lines_and_finished_records_diff_and_duration() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("call_edit").unwrap();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            5_000,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "edit_file".to_owned(),
                input: Some(json!({"path": "src/main.rs"})),
            }),
            5_100,
        );

        // Emit 30 progress lines; only the last 20 should remain
        let mut batch = String::new();
        for i in 1..=30 {
            let _ = writeln!(batch, "progress line {i}");
        }
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolProgress {
                turn_id,
                call_id: call_id.clone(),
                message: batch,
            }),
            5_200,
        );

        let tail = model.tool_progress_lines(&call_id).expect("tail present");
        assert_eq!(tail.len(), MAX_TOOL_PROGRESS_LINES);
        assert_eq!(tail.front().map(String::as_str), Some("progress line 11"));
        assert_eq!(tail.back().map(String::as_str), Some("progress line 30"));

        let fin_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "edit_file".to_owned(),
                is_error: false,
                output_preview: "applied 1 edit".to_owned(),
                output: Some(
                    "applied 1 edit:\n--- src/main.rs\n+++ src/main.rs\n@@ -1,1 +1,2 @@\n-a\n+b\n+c\n"
                        .to_owned(),
                ),
                spill_path: Some("/tmp/edit.spill".to_owned()),
                original_output_bytes: Some(2048),
            }),
            5_650,
        );
        assert!(fin_fx.items_changed_from.is_some());
        assert_eq!(model.tool_duration_ms(&call_id), Some(550));
        assert!(model.tool_progress_lines(&call_id).is_none());

        let card = model
            .items
            .iter()
            .find_map(|item| match item {
                DesktopTranscriptItem::ToolCall(c) if c.call_id == call_id => Some(c),
                _ => None,
            })
            .expect("tool card present");
        assert_eq!(card.status, ToolStatus::Succeeded);
        assert_eq!(card.added_lines, 2);
        assert_eq!(card.removed_lines, 1);
        assert!(card.has_diff());
        assert_eq!(card.spill_path.as_deref(), Some("/tmp/edit.spill"));
        assert_eq!(card.original_output_bytes, Some(2048));
        assert!(card.progress_message.is_none());
    }

    #[test]
    fn approval_queue_and_sandbox_warning_flags_lifecycle() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let c1 = ToolCallId::new("c1").unwrap();
        let c2 = ToolCallId::new("c2").unwrap();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_000,
        );
        let a1_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ApprovalRequested {
                turn_id,
                call_id: c1.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "rm -rf build", "bypass_sandbox": true}),
                capability: CapabilityKind::ProcessExec,
                reason: "[OUTSIDE SANDBOX] Needs host access".to_owned(),
                options: ApprovalOptions::default(),
            }),
            1_100,
        );
        assert_eq!(model.tab_status, TabStatus::AwaitingApproval);
        assert!(a1_fx.notify_user.is_some());
        let p1 = model.pending_approval.as_ref().expect("pending approval");
        assert!(p1.outside_sandbox && !p1.sandbox_retry);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ApprovalRequested {
                turn_id,
                call_id: c2.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "cargo test"}),
                capability: CapabilityKind::ProcessExec,
                reason: "[SANDBOX RETRY] blocked socket".to_owned(),
                options: ApprovalOptions::default(),
            }),
            1_200,
        );
        assert_eq!(model.pending_attention_count(), 2);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: c1,
                tool_name: "shell_exec".to_owned(),
                input: Some(json!({"command": "rm -rf build"})),
            }),
            1_300,
        );
        assert_eq!(
            model.pending_approval.as_ref().map(|p| &p.call_id),
            Some(&c2)
        );
        assert!(
            model
                .pending_approval
                .as_ref()
                .is_some_and(|p| p.sandbox_retry)
        );

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: c2,
                tool_name: "shell_exec".to_owned(),
                is_error: true,
                output_preview: "denied".to_owned(),
                output: None,
                spill_path: None,
                original_output_bytes: None,
            }),
            1_400,
        );
        assert!(model.pending_approval.is_none());
        assert_eq!(model.tab_status, TabStatus::Running);
    }

    #[test]
    fn user_question_queue_and_completion_lifecycle() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let q1 = ToolCallId::new("q1").unwrap();
        let q2 = ToolCallId::new("q2").unwrap();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_000,
        );
        let q_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::UserQuestionRequested {
                turn_id,
                call_id: q1.clone(),
                request: UserQuestionRequest {
                    question: "Use SQLite?".to_owned(),
                    options: vec![UserQuestionOption {
                        label: "Yes".to_owned(),
                        description: None,
                    }],
                    multi_select: false,
                    allow_freeform: true,
                },
            }),
            1_100,
        );
        assert_eq!(model.tab_status, TabStatus::AwaitingQuestion);
        assert!(q_fx.notify_user.is_some());

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::UserQuestionRequested {
                turn_id,
                call_id: q2.clone(),
                request: UserQuestionRequest {
                    question: "Enable WAL?".to_owned(),
                    options: vec![],
                    multi_select: false,
                    allow_freeform: true,
                },
            }),
            1_200,
        );
        assert_eq!(model.pending_attention_count(), 2);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: q1,
                tool_name: "ask_user".to_owned(),
                is_error: false,
                output_preview: "Yes".to_owned(),
                output: Some("Yes".to_owned()),
                spill_path: None,
                original_output_bytes: None,
            }),
            1_300,
        );
        assert_eq!(
            model.pending_question.as_ref().map(|q| &q.call_id),
            Some(&q2)
        );
        assert!(model.clear_pending_question(Some(&q2)));
        assert!(model.pending_question.is_none());
        assert_eq!(model.tab_status, TabStatus::Running);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn control_events_update_mode_thinking_model_title_todos_and_compaction() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let entry_id = EntryId::new();
        let sid = SessionId::new();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::SessionReady {
                session_id: sid,
                head_entry_id: Some(entry_id),
            }),
            100,
        );
        assert_eq!(model.session_id, Some(sid));
        assert_eq!(model.head_entry_id, Some(entry_id));

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TodoListUpdated {
                items: vec![TodoItem {
                    id: "1".to_owned(),
                    content: "Ship GPUI".to_owned(),
                    status: TodoStatus::InProgress,
                }],
            }),
            110,
        );
        assert_eq!(model.todos.len(), 1);

        let cp_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ContextCompacted {
                checkpoint_id: entry_id,
                covers_up_to: entry_id,
                estimated_tokens: 450,
            }),
            120,
        );
        assert!(cp_fx.refresh_status);
        assert!(matches!(
            model.items.last(),
            Some(DesktopTranscriptItem::CompactionDivider {
                estimated_tokens: 450,
                ..
            })
        ));

        let pr_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ContextPruned {
                covers_up_to: entry_id,
                pruned_count: 3,
                saved_bytes: 12_288,
            }),
            130,
        );
        assert!(pr_fx.refresh_status);

        let fork_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::SessionForked {
                from_entry_id: entry_id,
                new_head_id: entry_id,
            }),
            140,
        );
        assert!(fork_fx.refresh_changes && fork_fx.refresh_rewind_points);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::AutoEdit,
            }),
            150,
        );
        assert_eq!(model.policy_mode, PolicyMode::AutoEdit);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            }),
            160,
        );
        assert_eq!(model.thinking.effort, Some(ReasoningEffort::High));

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelChanged {
                previous: "claude-sonnet-4".to_owned(),
                current: "gpt-6.3".to_owned(),
            }),
            170,
        );
        assert_eq!(model.model_id, "gpt-6.3");

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::SessionRenamed {
                title: "Desktop Refactor".to_owned(),
            }),
            180,
        );
        assert_eq!(model.title.as_deref(), Some("Desktop Refactor"));

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ApprovalReviewed {
                turn_id,
                call_id: ToolCallId::new("c_rev").unwrap(),
                tool_name: "shell_exec".to_owned(),
                review: Box::new(ReviewAudit {
                    approval_id: ApprovalId::new(),
                    reviewer: "policy-bot".to_owned(),
                    kind: ApprovalKind::ToolCall,
                    outcome: ReviewOutcome::ApproveOnce,
                    reason: "safe test".to_owned(),
                    latency_ms: 42,
                    usage: TokenUsage::default(),
                }),
            }),
            190,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::SessionApprovalsCleared { cleared_count: 4 }),
            200,
        );
        // Model, effort, policy, rename, and approval-clear updates must not pollute chat history.
        assert!(!model.items.iter().any(|item| matches!(
            item,
            DesktopTranscriptItem::SystemNotice { text, .. }
                if text.starts_with("Model:")
                    || text.starts_with("Policy mode:")
                    || text.starts_with("Thinking effort:")
                    || text.starts_with("Session title:")
                    || text.contains("session tool approval")
        )));
        assert!(matches!(
            model.items.last(),
            Some(DesktopTranscriptItem::SystemNotice { text, .. })
                if text.contains("shell_exec")
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn bridge_metadata_events_update_status_catalog_changes_rewind_and_auth() {
        let (mut model, _) = open_test_session(true);
        let sid = SessionId::new();
        let entry_id = EntryId::new();

        let status = SessionStatus {
            session_id: sid,
            title: Some("Desktop Refactor".to_owned()),
            workspace_root: Some("/tmp/medal-repo".to_owned()),
            model: "gpt-6.3".to_owned(),
            provider: Some("openai".to_owned()),
            head_entry_id: Some(entry_id),
            policy_mode: PolicyMode::AutoEdit,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            budget: ContextBudget::default(),
            cumulative_usage: TokenUsage {
                input_tokens: 2_000,
                output_tokens: 500,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            context: ContextBreakdown {
                system_prompt_tokens: 100,
                tools_tokens: 200,
                compaction_summary_tokens: 0,
                messages_tokens: 500,
                total_estimated_tokens: 800,
                estimate_source: TokenEstimateSource::Heuristic,
                context_window: 200_000,
                effective_input_limit: 180_000,
                compaction_trigger_tokens: 150_000,
                utilization_percent: 1,
                needs_compaction: false,
                checkpoint_id: None,
                active_message_count: 2,
                active_entry_count: 3,
                total_dag_entries: 3,
            },
            todos: vec![],
        };
        let _ = apply_bridge_event_at(&mut model, BridgeEvent::StatusUpdated(status), 210);
        assert_eq!(model.provider_id, "openai");
        assert_eq!(model.cumulative_usage.total_tokens(), 2_500);

        let cat_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::CatalogUpdated {
                models: vec![CatalogModelChoice {
                    provider_id: "openai".to_owned(),
                    model_id: "gpt-6.3".to_owned(),
                    display_name: "GPT 6.3".to_owned(),
                    protocol: WireProtocol::OpenAiResponses,
                    context_window: 200_000,
                    max_output_tokens: 16_000,
                    supports_thinking: true,
                    pricing: Some(test_pricing()),
                    auth_ready: true,
                    auth_tag: Some("auth.json".to_owned()),
                }],
                configured_providers: vec![ProviderAuthSummary {
                    provider_id: "openai".to_owned(),
                    masked_secret: "sk-…1234".to_owned(),
                    base_url: None,
                    protocol: Some(WireProtocol::OpenAiResponses),
                    is_keychain: false,
                }],
                permission_rules: vec![PolicyRule {
                    id: "r1".to_owned(),
                    action: PolicyAction::Allow,
                    tool_pattern: Some("read_file".to_owned()),
                    capability: None,
                    hard_deny: false,
                    reason: None,
                }],
            },
            220,
        );
        assert!(cat_fx.catalog_updated);
        assert_eq!(model.catalog_models.len(), 1);
        assert_eq!(model.permission_rules.len(), 1);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::ChangesUpdated {
                from_turn: 1,
                summary: ChangesSummaryView {
                    rows: vec![ChangeRowView {
                        index: 1,
                        path: PathBuf::from("src/lib.rs"),
                        status: ChangeStatusView::Ready,
                        first_turn: 1,
                        last_turn: 1,
                        edit_count: 1,
                        interrupted: false,
                        is_created: false,
                    }],
                    missing_snapshots: 0,
                    has_pending_restore: false,
                    restored_count: 0,
                },
            },
            230,
        );
        assert_eq!(model.changes.rows.len(), 1);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::ChangeDiffLoaded {
                path: "src/lib.rs".to_owned(),
                diff_text: "--- a\n+++ b\n".to_owned(),
            },
            240,
        );
        assert!(model.loaded_change_diff.is_some());

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::RewindPointsUpdated(vec![RewindPoint {
                turn_index: 1,
                user_entry_id: entry_id,
                parent_entry_id: None,
                preview: "hello".to_owned(),
                raw_input: "hello world".to_owned(),
                timestamp_ms: 100,
            }]),
            250,
        );
        assert_eq!(model.rewind_points.len(), 1);

        let rw_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::RewindCompleted {
                prefill_input: Some("hello world".to_owned()),
                restored_files: 2,
            },
            260,
        );
        assert_eq!(
            model.pending_composer_prefill.as_deref(),
            Some("hello world")
        );
        assert!(rw_fx.refresh_changes && rw_fx.refresh_status && rw_fx.refresh_rewind_points);

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::AuthSaved {
                message: "Saved key".to_owned(),
                provider_ready: true,
            },
            270,
        );
        assert!(model.provider_ready);
        assert_eq!(model.auth_status_message.as_deref(), Some("Saved key"));

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::ProbeFinished(Ok("200 OK".to_owned())),
            280,
        );
        assert_eq!(model.last_probe_result, Some(Ok("200 OK".to_owned())));
    }

    #[test]
    fn error_events_session_busy_and_bridge_closed_lifecycle() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let sid = SessionId::new();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Notice {
                text: "Config reloaded".to_owned(),
                is_error: false,
            },
            290,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            300,
        );

        let rec_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::Error {
                turn_id: Some(turn_id),
                code: ErrorCode::Tool,
                message: "minor tool warning".to_owned(),
                recoverable: true,
            }),
            310,
        );
        assert!(model.is_busy);
        assert!(rec_fx.notify_user.is_none());

        let fatal_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::Error {
                turn_id: Some(turn_id),
                code: ErrorCode::Provider,
                message: "invalid api key".to_owned(),
                recoverable: false,
            }),
            320,
        );
        assert!(!model.is_busy);
        assert_eq!(model.tab_status, TabStatus::Error);
        assert!(fatal_fx.notify_user.is_some());

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::SessionBusy {
                session_id: sid,
                message: "locked by pid 1234".to_owned(),
            },
            330,
        );
        assert_eq!(model.tab_status, TabStatus::Error);
        assert!(model.session_busy_error.is_some());

        let close_fx = apply_bridge_event_at(&mut model, BridgeEvent::BridgeClosed, 340);
        assert!(close_fx.bridge_closed);
        assert!(model.bridge_closed);
        assert!(!model.is_busy);
    }

    #[test]
    fn tool_finished_without_tool_started_commits_denied_card() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("denied_direct").unwrap();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            100,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "shell_exec".to_owned(),
                is_error: true,
                output_preview: "policy denied".to_owned(),
                output: Some("hard deny rule".to_owned()),
                spill_path: None,
                original_output_bytes: None,
            }),
            200,
        );

        assert!(matches!(
            model.items.last(),
            Some(DesktopTranscriptItem::ToolCall(card))
                if card.call_id == call_id
                    && card.status == ToolStatus::Failed
                    && card.is_error
                    && card.output_preview.as_deref() == Some("policy denied")
        ));
    }

    #[test]
    fn approval_decision_helper_round_trip_check() {
        // Sanity check that clear_pending_approval handles mismatch cleanly
        let (mut model, _) = open_test_session(true);
        let call = ToolCallId::new("c1").unwrap();
        let other = ToolCallId::new("c2").unwrap();
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ApprovalRequested {
                turn_id: TurnId::new(),
                call_id: call.clone(),
                tool_name: "write_file".to_owned(),
                input: json!({"path": "a.txt"}),
                capability: CapabilityKind::FsWrite,
                reason: "write".to_owned(),
                options: ApprovalOptions {
                    session_decision: Some(ApprovalDecision::ApproveForSession),
                    session_scope: None,
                    allow_auto_edit: true,
                },
            }),
            100,
        );
        assert!(!model.clear_pending_approval(Some(&other)));
        assert!(model.pending_approval.is_some());
        assert!(model.clear_pending_approval(Some(&call)));
        assert!(model.pending_approval.is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn v2_bridge_events_update_config_git_and_bg_jobs() {
        use crate::runtime::protocol::{BgJobView, GhPrState, GitOverviewView, RuntimePrefsView};
        use medal_app::resume::ResumeConfig;
        use medal_app::sandbox::SandboxPreferences;
        use medal_bootstrap::reviewer::ApprovalConfig;
        use medal_core::CacheTtl;

        let (mut model, _) = open_test_session(true);

        let snap = ConfigSnapshot {
            approval: ApprovalConfig::default(),
            sandbox_prefs: SandboxPreferences::default(),
            sandbox_enabled: false,
            read_only: false,
            custom_models: std::collections::BTreeMap::new(),
            runtime: RuntimePrefsView {
                default_provider: Some("anthropic".to_owned()),
                default_model: Some("claude-sonnet-5-6".to_owned()),
                default_effort: Some("medium".to_owned()),
                default_policy_mode: Some("standard".to_owned()),
                cache_ttl: CacheTtl::Standard,
                load_skills: true,
                load_project_memory: true,
                strict_read_before_edit: true,
                synthesize_on_max_steps: true,
                max_tokens: 16_384,
                saved_max_tokens: None,
                max_turn_steps: None,
                max_subagent_steps: None,
                max_turn_duration_secs: None,
                subagent_timeout_secs: Some(600),
                saved_subagent_timeout_secs: None,
                max_provider_retries: 5,
                resume: ResumeConfig::default(),
            },
            skills: Vec::new(),
            memory_files: Vec::new(),
            trust_project_config: false,
            has_project_config: false,
            catalog_model_count: 12,
        };
        let fx =
            apply_bridge_event_at(&mut model, BridgeEvent::ConfigSnapshot(Box::new(snap)), 100);
        assert!(fx.config_updated);
        assert!(!model.sandbox_enabled);
        assert_eq!(
            model
                .config_snapshot
                .as_ref()
                .map(|c| c.catalog_model_count),
            Some(12)
        );

        let git_fx = apply_bridge_event_at(
            &mut model,
            BridgeEvent::GitOverviewUpdated(GitOverviewView {
                is_git_repo: true,
                branches: vec!["feat/v2".into()],
                branch: Some("feat/v2".to_owned()),
                upstream: Some("origin/feat/v2".to_owned()),
                ahead: 2,
                behind: 0,
                files: Vec::new(),
                commits: Vec::new(),
                pr_state: GhPrState::NoPr,
            }),
            200,
        );
        assert!(git_fx.tab_meta_changed);
        assert_eq!(model.git_branch.as_deref(), Some("feat/v2"));

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::BgJobsUpdated(vec![BgJobView {
                id: "bg_1".to_owned(),
                command: "cargo watch".to_owned(),
                cwd: ".".to_owned(),
                status: "running".to_owned(),
                running: true,
                elapsed_ms: 500,
            }]),
            300,
        );
        assert_eq!(model.bg_jobs.len(), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn reused_tool_call_id_out_of_order_approval_cancel_and_unpriced_model_regressions() {
        let mut model = SessionModel::new(PathBuf::from("/tmp"));
        let shared_id = ToolCallId::new("ollama_call_1").expect("valid tool call id");
        let turn1 = TurnId::new();
        let turn2 = TurnId::new();

        // 1. Reused synthetic ToolCallId across turns must not overwrite completed history.
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id: turn1 }),
            10,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id: turn1,
                call_id: shared_id.clone(),
                tool_name: "read_file".to_owned(),
                input: Some(json!({ "path": "first.rs" })),
            }),
            20,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id: turn1,
                call_id: shared_id.clone(),
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "first output".to_owned(),
                output: Some("first output".to_owned()),
                spill_path: None,
                original_output_bytes: Some(12),
            }),
            30,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnCompleted {
                turn_id: turn1,
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            }),
            40,
        );

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id: turn2 }),
            50,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id: turn2,
                call_id: shared_id,
                tool_name: "read_file".to_owned(),
                input: Some(json!({ "path": "second.rs" })),
            }),
            60,
        );

        let tool_cards: Vec<&ToolCardState> = model
            .items
            .iter()
            .filter_map(|item| match item {
                DesktopTranscriptItem::ToolCall(card) => Some(card.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(tool_cards.len(), 2);
        assert_eq!(tool_cards[0].status, ToolStatus::Succeeded);
        assert_eq!(tool_cards[0].output.as_deref(), Some("first output"));
        assert_eq!(tool_cards[1].status, ToolStatus::Running);

        // 2. Cancelling a turn finalizes in-flight tool cards instead of leaving spinners stuck.
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::TurnCompleted {
                turn_id: turn2,
                usage: TokenUsage::default(),
                stop_reason: StopReason::Cancelled,
            }),
            70,
        );
        let second_card = model
            .items
            .iter()
            .filter_map(|item| match item {
                DesktopTranscriptItem::ToolCall(card) => Some(card.as_ref()),
                _ => None,
            })
            .nth(1)
            .expect("second tool card");
        assert_eq!(second_card.status, ToolStatus::Failed);
        assert!(!model.is_busy);

        // 3. Out-of-order clear_pending_approval evicts a queued item without clobbering front.
        let call_a = ToolCallId::new("call_a").expect("call_a");
        let call_b = ToolCallId::new("call_b").expect("call_b");
        for cid in [&call_a, &call_b] {
            let _ = apply_bridge_event_at(
                &mut model,
                BridgeEvent::Agent(AgentEvent::ApprovalRequested {
                    turn_id: turn2,
                    call_id: cid.clone(),
                    tool_name: "shell_exec".to_owned(),
                    input: json!({ "command": "echo hi" }),
                    capability: CapabilityKind::ProcessExec,
                    reason: "needs approval".to_owned(),
                    options: ApprovalOptions::default(),
                }),
                80,
            );
        }
        assert_eq!(
            model.pending_approval.as_ref().map(|a| &a.call_id),
            Some(&call_a)
        );
        assert_eq!(model.approval_queue.len(), 1);
        assert!(model.clear_pending_approval(Some(&call_b)));
        assert_eq!(
            model.pending_approval.as_ref().map(|a| &a.call_id),
            Some(&call_a)
        );
        assert_eq!(model.approval_queue.len(), 0);

        // 4. Switching to an unpriced local model clears stale pricing from the previous model.
        let priced = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cache_read_per_mtok: Some(0.3),
            cache_write_per_mtok: Some(3.75),
        };
        Arc::make_mut(&mut model.catalog_models).push(CatalogModelChoice {
            provider_id: "anthropic".to_owned(),
            model_id: "claude-sonnet-5-6".to_owned(),
            display_name: "Claude Sonnet".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            context_window: 200_000,
            max_output_tokens: 16_384,
            supports_thinking: true,
            pricing: Some(priced),
            auth_ready: true,
            auth_tag: None,
        });
        Arc::make_mut(&mut model.catalog_models).push(CatalogModelChoice {
            provider_id: "ollama".to_owned(),
            model_id: "qwen3-local-unpriced".to_owned(),
            display_name: "Qwen3 Local".to_owned(),
            protocol: WireProtocol::OllamaNative,
            context_window: 65_536,
            max_output_tokens: 8_192,
            supports_thinking: false,
            pricing: None,
            auth_ready: true,
            auth_tag: None,
        });
        model.provider_id = "anthropic".to_owned();
        model.pricing = Some(priced);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "qwen3-local-unpriced".to_owned(),
            }),
            90,
        );
        assert_eq!(model.pricing, None);
        assert_eq!(model.provider_id, "ollama");

        // Switching to a completely unknown model must also clear stale pricing.
        model.pricing = Some(priced);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "custom-unlisted-model".to_owned(),
            }),
            95,
        );
        assert_eq!(model.pricing, None);

        // 4b. Switching to a custom/unlisted model not present in catalog also clears pricing.
        model.pricing = Some(priced);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "custom-unlisted-model".to_owned(),
            }),
            95,
        );
        assert_eq!(model.pricing, None);

        // 5. Optimistic `is_busy` set before `TurnStarted` resets cleanly on error Notice,
        //    and consecutive identical errors still bump `error_seq`.
        let seq_before = model.error_seq;
        model.is_busy = true;
        model.active_turn_id = None;
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Notice {
                text: "Submission failed: offline".to_owned(),
                is_error: true,
            },
            100,
        );
        assert!(!model.is_busy);
        assert_eq!(model.error_seq, seq_before + 1);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Notice {
                text: "Submission failed: offline".to_owned(),
                is_error: true,
            },
            105,
        );
        assert_eq!(model.error_seq, seq_before + 2);
    }

    #[test]
    fn selective_revisions_compacting_stale_diff_ids_and_repeated_review_error_reset() {
        let (mut model, _) = open_test_session(true);
        let turn_id = TurnId::new();
        let before = model.revisions;

        // Streaming batch bumps `streaming` (and header/composer only on idle->busy transition).
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "chunk 1".to_owned(),
                thinking_delta: String::new(),
            },
            100,
        );
        let after_first = model.revisions;
        assert!(after_first.streaming > before.streaming);
        assert_eq!(after_first.git, before.git);
        assert_eq!(after_first.changes, before.changes);
        assert_eq!(after_first.modals, before.modals);

        // Second streaming chunk while already busy must NOT bump header/sidebar/composer/git/changes.
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: " chunk 2".to_owned(),
                thinking_delta: String::new(),
            },
            116,
        );
        assert!(model.revisions.streaming > after_first.streaming);
        assert_eq!(model.revisions.header, after_first.header);
        assert_eq!(model.revisions.sidebar_meta, after_first.sidebar_meta);
        assert_eq!(model.revisions.composer, after_first.composer);

        // Compaction lifecycle toggles `compacting` deterministically.
        let _ = apply_bridge_event_at(&mut model, BridgeEvent::CompactionStarted, 120);
        assert!(model.compacting);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::CompactionFinished(Err("offline".to_owned())),
            130,
        );
        assert!(!model.compacting);

        // Stale Git/Change diff responses with older request_id are ignored.
        let req1 = model.begin_git_diff_load();
        let req2 = model.begin_git_diff_load();
        assert!(model.git_diff_loading);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::GitDiffResult {
                request_id: req1,
                title: "stale.rs".to_owned(),
                staged: Some(false),
                result: Ok("stale diff".to_owned()),
            },
            140,
        );
        assert!(model.git_diff_loading);
        assert!(model.loaded_git_diff.is_none());

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::GitDiffResult {
                request_id: req2,
                title: "fresh.rs".to_owned(),
                staged: Some(true),
                result: Ok("+fresh".to_owned()),
            },
            150,
        );
        assert!(!model.git_diff_loading);
        assert_eq!(model.loaded_git_diff_staged, Some(true));
        assert_eq!(
            model.loaded_git_diff.as_ref().map(|(t, _)| t.as_str()),
            Some("fresh.rs")
        );

        // Repeated identical code-review errors must always unblock `review_submitting`.
        let r1 = model.begin_code_review();
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::CodeReviewFailed {
                request_seq: r1,
                error: "no uncommitted changes found".to_owned(),
            },
            160,
        );
        assert!(!model.review_submitting);
        let r2 = model.begin_code_review();
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::CodeReviewFailed {
                request_seq: r2,
                error: "no uncommitted changes found".to_owned(),
            },
            170,
        );
        assert!(!model.review_submitting);
    }

    #[test]
    fn config_auth_and_model_updates_do_not_append_transcript_notices() {
        let (mut model, _) = open_test_session(true);
        let initial_len = model.items.len();

        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::AuthSaved {
                message: "saved credentials for 'my-gateway'".to_owned(),
                provider_ready: true,
            },
            100,
        );
        let _ = apply_bridge_event_at(&mut model, BridgeEvent::ModelsDevSynced(Ok(42)), 110);
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::ConfigError("Failed to save default settings: invalid".to_owned()),
            120,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ModelChanged {
                previous: "deepseek".to_owned(),
                current: "workbuddy-ai/deepseek-v4.1-flash".to_owned(),
            }),
            130,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            }),
            140,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::Yolo,
            }),
            150,
        );
        let _ = apply_bridge_event_at(
            &mut model,
            BridgeEvent::Agent(AgentEvent::SessionRenamed {
                title: "My Session".to_owned(),
            }),
            160,
        );

        assert_eq!(model.items.len(), initial_len);
        assert_eq!(
            model.auth_status_message.as_deref(),
            Some("saved credentials for 'my-gateway'")
        );
        assert_eq!(
            model.last_error.as_deref(),
            Some("Failed to save default settings: invalid")
        );
        assert!(model.error_seq >= 1);
        assert_eq!(model.model_id, "workbuddy-ai/deepseek-v4.1-flash");
        assert_eq!(model.thinking.effort, Some(ReasoningEffort::High));
        assert_eq!(model.policy_mode, PolicyMode::Yolo);
        assert_eq!(model.title.as_deref(), Some("My Session"));
    }
}
