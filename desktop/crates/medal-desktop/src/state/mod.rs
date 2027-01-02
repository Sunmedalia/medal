//! Desktop application state, GPUI [`SessionViewModel`] entity, pure-function event reducers,
//! and transcript hydration.

pub mod app_state;
pub mod reducer;
pub mod transcript;
pub mod types;

use std::collections::HashSet;
use std::path::PathBuf;

use gpui::{App, AppContext as _, Context, Entity};
use medal_protocol::ToolCallId;

use crate::runtime::protocol::{AttachmentDraft, BridgeEvent};
use crate::state::reducer::{
    DesktopNotice, ReducerEffects, SessionModel, apply_bridge_event, apply_bridge_event_at,
    current_unix_ms,
};
use crate::state::types::{
    DesktopTranscriptItem, InspectorTab, SessionRevisions, TabId, TabMetaSnapshot,
};

pub use crate::state::app_state::{AppState, TabEntry, WindowRegistry, WindowRegistryEntry};
pub use crate::state::reducer::{
    MAX_TOOL_PROGRESS_LINES, apply_bridge_event as reduce_bridge_event,
};
pub use crate::state::transcript::{
    count_unified_diff_stats, extract_unified_diff, format_thinking_label, format_tool_header,
    format_tool_target, hydrate_entries,
};
pub use crate::state::types::{SessionRevisions as ViewRevisions, TabMetaSnapshot as TabSnapshot};

/// Per-tab GPUI entity wrapping [`SessionModel`] alongside UI-local view state.
///
/// All state transitions have zero-GPU `*_pure` counterparts so view-model invariants can be tested
/// deterministically without initializing a window or GPU context.
#[derive(Debug, Clone)]
pub struct SessionViewModel {
    /// Owning workspace tab identifier.
    pub tab_id: TabId,
    /// Pure event-reduced session state.
    pub model: SessionModel,
    /// Tool call IDs whose progressive-disclosure cards are currently expanded.
    pub expanded_tool_calls: HashSet<ToolCallId>,
    /// Transcript item IDs of [`DesktopTranscriptItem::AssistantThinking`] blocks currently expanded.
    pub expanded_thinking_ids: HashSet<u64>,
    /// Selected 1-based change row index in the Changes inspector tab.
    pub selected_change_index: Option<usize>,
    /// Active inspector drawer tab for this session.
    pub inspector_tab: InspectorTab,
    /// Whether the transcript list is pinned to the bottom (auto-follow mode).
    pub pinned_to_bottom: bool,
    /// Unread update count accumulated while scrolled away from the bottom.
    pub unread_count: usize,
    /// Attachments currently staged in the composer prior to prompt submission.
    pub attachments: Vec<AttachmentDraft>,
    /// Composer text prefill populated after a rewind completes (consumed once by the composer).
    pub composer_prefill: Option<String>,
}

impl SessionViewModel {
    /// Construct a new [`SessionViewModel`] bound to `tab_id` and `workspace_root`.
    pub fn new(tab_id: TabId, workspace_root: PathBuf) -> Self {
        Self {
            tab_id,
            model: SessionModel::new(workspace_root),
            expanded_tool_calls: HashSet::new(),
            expanded_thinking_ids: HashSet::new(),
            selected_change_index: None,
            inspector_tab: InspectorTab::Changes,
            pinned_to_bottom: true,
            unread_count: 0,
            attachments: Vec::new(),
            composer_prefill: None,
        }
    }

    /// Allocate a [`SessionViewModel`] as a GPUI [`Entity`].
    pub fn create(tab_id: TabId, workspace_root: PathBuf, cx: &mut App) -> Entity<Self> {
        cx.new(|_cx| Self::new(tab_id, workspace_root))
    }

    /// Return current per-domain revision counters for selective GPUI observer gating.
    pub const fn revisions(&self) -> SessionRevisions {
        self.model.revisions
    }

    /// Build a lightweight [`TabMetaSnapshot`] without cloning transcript items or heavy caches.
    pub fn tab_meta_snapshot(&self) -> TabMetaSnapshot {
        self.model.tab_meta_snapshot()
    }

    /// Apply an incoming [`BridgeEvent`], synchronize UI-local expansion/prefill state, and notify
    /// GPUI observers.
    pub fn apply_event(&mut self, event: BridgeEvent, cx: &mut Context<Self>) -> ReducerEffects {
        let effects = self.apply_event_pure(event);
        cx.notify();
        effects
    }

    /// Apply a drained burst of [`BridgeEvent`]s and emit a single `cx.notify()` (zero notify
    /// when `events` is empty).
    pub fn apply_events_batch(
        &mut self,
        events: impl IntoIterator<Item = BridgeEvent>,
        cx: &mut Context<Self>,
    ) -> ReducerEffects {
        let (effects, applied_any) = self.apply_events_batch_pure(events);
        if applied_any {
            cx.notify();
        }
        effects
    }

    /// Pure version of [`Self::apply_events_batch`], returning `(merged_effects, applied_any)`.
    pub fn apply_events_batch_pure(
        &mut self,
        events: impl IntoIterator<Item = BridgeEvent>,
    ) -> (ReducerEffects, bool) {
        let mut merged = ReducerEffects::default();
        let mut applied_any = false;
        for event in events {
            let fx = self.apply_event_pure(event);
            merged.merge(fx);
            applied_any = true;
        }
        (merged, applied_any)
    }

    /// Pure version of [`Self::apply_event`] usable without a GPUI [`Context`].
    pub fn apply_event_pure(&mut self, event: BridgeEvent) -> ReducerEffects {
        let effects = apply_bridge_event(&mut self.model, event);
        self.sync_after_effects(&effects);
        effects
    }

    /// Deterministic timestamped variant of [`Self::apply_event_pure`] for unit tests.
    pub fn apply_event_at_pure(&mut self, event: BridgeEvent, now_ms: i64) -> ReducerEffects {
        let effects = apply_bridge_event_at(&mut self.model, event, now_ms);
        self.sync_after_effects(&effects);
        effects
    }

    /// Optimistically append a submitted user prompt (consuming staged attachments if provided) and
    /// notify GPUI observers.
    pub fn submit_user_prompt(
        &mut self,
        text: String,
        attachments: &[AttachmentDraft],
        cx: &mut Context<Self>,
    ) -> ReducerEffects {
        let effects = self.submit_user_prompt_pure(text, attachments, current_unix_ms());
        cx.notify();
        effects
    }

    /// Pure version of [`Self::submit_user_prompt`].
    pub fn submit_user_prompt_pure(
        &mut self,
        text: String,
        attachments: &[AttachmentDraft],
        timestamp_ms: i64,
    ) -> ReducerEffects {
        self.pinned_to_bottom = true;
        self.unread_count = 0;
        self.model.push_user_prompt(text, attachments, timestamp_ms)
    }

    /// Toggle the expanded state of a tool call card by [`ToolCallId`] and notify observers.
    ///
    /// Returns the transcript item index if a matching [`DesktopTranscriptItem::ToolCall`] was
    /// updated so callers can splice that row cleanly.
    pub fn toggle_tool_expanded(
        &mut self,
        call_id: &ToolCallId,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let idx = self.toggle_tool_expanded_pure(call_id);
        cx.notify();
        idx
    }

    /// Pure version of [`Self::toggle_tool_expanded`].
    pub fn toggle_tool_expanded_pure(&mut self, call_id: &ToolCallId) -> Option<usize> {
        let expanded = if self.expanded_tool_calls.contains(call_id) {
            self.expanded_tool_calls.remove(call_id);
            false
        } else {
            self.expanded_tool_calls.insert(call_id.clone());
            true
        };

        for card in &mut self.model.streaming.active_tools {
            if card.call_id == *call_id {
                card.expanded = expanded;
            }
        }

        let mut updated_idx = None;
        for (idx, item) in self.model.items.iter_mut().enumerate() {
            if let DesktopTranscriptItem::ToolCall(card) = item
                && card.call_id == *call_id
            {
                card.expanded = expanded;
                updated_idx = Some(idx);
            }
        }
        self.model.revisions.bump_transcript();
        updated_idx
    }

    /// Whether a given [`ToolCallId`] card is currently expanded.
    pub fn is_tool_expanded(&self, call_id: &ToolCallId) -> bool {
        self.expanded_tool_calls.contains(call_id)
    }

    /// Dismiss any `SessionBusy` diagnostic stored on [`SessionModel`] and notify observers.
    pub fn clear_session_busy_error(&mut self, cx: &mut Context<Self>) {
        if self.model.clear_session_busy_error() {
            cx.notify();
        }
    }

    /// Toggle the expanded state of an [`DesktopTranscriptItem::AssistantThinking`] item by its
    /// transcript index and notify observers.
    pub fn toggle_thinking_expanded(&mut self, item_index: usize, cx: &mut Context<Self>) -> bool {
        let changed = self.toggle_thinking_expanded_pure(item_index);
        if changed {
            cx.notify();
        }
        changed
    }

    /// Pure version of [`Self::toggle_thinking_expanded`].
    pub fn toggle_thinking_expanded_pure(&mut self, item_index: usize) -> bool {
        let Some(DesktopTranscriptItem::AssistantThinking { id, collapsed, .. }) =
            self.model.items.get_mut(item_index)
        else {
            return false;
        };
        let item_id = *id;
        if self.expanded_thinking_ids.contains(&item_id) {
            self.expanded_thinking_ids.remove(&item_id);
            *collapsed = true;
        } else {
            self.expanded_thinking_ids.insert(item_id);
            *collapsed = false;
        }
        self.model.revisions.bump_transcript();
        true
    }

    /// Toggle an [`DesktopTranscriptItem::AssistantThinking`] block by its stable transcript item ID.
    ///
    /// Returns the updated item index if found.
    pub fn toggle_thinking_by_id(&mut self, item_id: u64, cx: &mut Context<Self>) -> Option<usize> {
        let idx = self.toggle_thinking_by_id_pure(item_id);
        if idx.is_some() {
            cx.notify();
        }
        idx
    }

    /// Pure version of [`Self::toggle_thinking_by_id`].
    pub fn toggle_thinking_by_id_pure(&mut self, item_id: u64) -> Option<usize> {
        let idx = self.model.items.iter().position(|item| {
            matches!(item, DesktopTranscriptItem::AssistantThinking { id, .. } if *id == item_id)
        })?;
        self.toggle_thinking_expanded_pure(idx).then_some(idx)
    }

    /// Whether a thinking block with stable ID `item_id` is currently expanded.
    pub fn is_thinking_expanded(&self, item_id: u64) -> bool {
        self.expanded_thinking_ids.contains(&item_id)
    }

    /// Clear the active pending tool approval (promoting the next queued approval if present) and
    /// notify observers.
    pub fn clear_pending_approval(
        &mut self,
        call_id: Option<&ToolCallId>,
        cx: &mut Context<Self>,
    ) -> bool {
        let cleared = self.clear_pending_approval_pure(call_id);
        if cleared {
            cx.notify();
        }
        cleared
    }

    /// Pure version of [`Self::clear_pending_approval`].
    pub fn clear_pending_approval_pure(&mut self, call_id: Option<&ToolCallId>) -> bool {
        self.model.clear_pending_approval(call_id)
    }

    /// Clear the active pending `ask_user` question (promoting the next queued question if present)
    /// and notify observers.
    pub fn clear_pending_question(
        &mut self,
        call_id: Option<&ToolCallId>,
        cx: &mut Context<Self>,
    ) -> bool {
        let cleared = self.clear_pending_question_pure(call_id);
        if cleared {
            cx.notify();
        }
        cleared
    }

    /// Pure version of [`Self::clear_pending_question`].
    pub fn clear_pending_question_pure(&mut self, call_id: Option<&ToolCallId>) -> bool {
        self.model.clear_pending_question(call_id)
    }

    /// Stage a file or clipboard image attachment in the composer and notify observers.
    pub fn push_attachment(&mut self, draft: AttachmentDraft, cx: &mut Context<Self>) {
        self.push_attachment_pure(draft);
        cx.notify();
    }

    /// Pure version of [`Self::push_attachment`].
    pub fn push_attachment_pure(&mut self, draft: AttachmentDraft) {
        self.attachments.push(draft);
        self.model.revisions.bump_composer();
    }

    /// Remove a staged composer attachment by index and notify observers.
    pub fn remove_attachment(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AttachmentDraft> {
        let removed = self.remove_attachment_pure(index);
        if removed.is_some() {
            cx.notify();
        }
        removed
    }

    /// Pure version of [`Self::remove_attachment`].
    pub fn remove_attachment_pure(&mut self, index: usize) -> Option<AttachmentDraft> {
        if index < self.attachments.len() {
            self.model.revisions.bump_composer();
            Some(self.attachments.remove(index))
        } else {
            None
        }
    }

    /// Take and clear all staged composer attachments upon prompt submission and notify observers.
    pub fn take_attachments(&mut self, cx: &mut Context<Self>) -> Vec<AttachmentDraft> {
        let taken = self.take_attachments_pure();
        if !taken.is_empty() {
            cx.notify();
        }
        taken
    }

    /// Pure version of [`Self::take_attachments`].
    pub fn take_attachments_pure(&mut self) -> Vec<AttachmentDraft> {
        let taken = std::mem::take(&mut self.attachments);
        if !taken.is_empty() {
            self.model.revisions.bump_composer();
        }
        taken
    }

    /// Clear all staged composer attachments without returning them.
    pub fn clear_attachments(&mut self, cx: &mut Context<Self>) {
        if !self.attachments.is_empty() {
            self.attachments.clear();
            self.model.revisions.bump_composer();
            cx.notify();
        }
    }

    /// Consume any pending composer prefill text populated by `RewindCompleted`.
    pub fn take_composer_prefill(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let prefill = self.take_composer_prefill_pure();
        if prefill.is_some() {
            cx.notify();
        }
        prefill
    }

    /// Pure version of [`Self::take_composer_prefill`].
    pub fn take_composer_prefill_pure(&mut self) -> Option<String> {
        let prefill = self.composer_prefill.take();
        if prefill.is_some() {
            self.model.revisions.bump_composer();
        }
        prefill
    }

    /// Explicitly set or clear composer prefill text.
    pub fn set_composer_prefill(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        self.composer_prefill = text;
        self.model.revisions.bump_composer();
        cx.notify();
    }

    /// Update the selected 1-based change row index in the Changes inspector tab.
    pub fn set_selected_change(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if self.selected_change_index != index {
            self.selected_change_index = index;
            self.model.revisions.bump_changes();
            cx.notify();
        }
    }

    /// Switch this session's active inspector tab.
    pub fn set_inspector_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.inspector_tab != tab {
            self.inspector_tab = tab;
            self.model.revisions.bump_header();
            cx.notify();
        }
    }

    /// Update transcript bottom-pinning state; pinning to bottom clears unread counts.
    pub fn set_pinned_to_bottom(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.set_pinned_to_bottom_pure(pinned);
        cx.notify();
    }

    /// Pure version of [`Self::set_pinned_to_bottom`].
    pub fn set_pinned_to_bottom_pure(&mut self, pinned: bool) {
        self.pinned_to_bottom = pinned;
        if pinned {
            self.unread_count = 0;
        }
    }

    /// Clear unread transcript counter.
    pub fn mark_read(&mut self, cx: &mut Context<Self>) {
        if self.unread_count > 0 {
            self.unread_count = 0;
            cx.notify();
        }
    }

    /// Convenience display title forwarded from [`SessionModel::display_title`].
    pub fn display_title(&self) -> String {
        self.model.display_title()
    }

    /// Whether any human-in-the-loop approval or question is waiting on this session.
    pub fn has_pending_attention(&self) -> bool {
        self.model.pending_attention_count() > 0
    }

    /// Number of pending human-in-the-loop approvals and questions on this session.
    pub fn pending_attention_count(&self) -> usize {
        self.model.pending_attention_count()
    }

    fn sync_after_effects(&mut self, effects: &ReducerEffects) {
        if effects.full_list_reset {
            self.expanded_tool_calls.clear();
            self.expanded_thinking_ids.clear();
            self.attachments.clear();
            self.composer_prefill = None;
            self.selected_change_index = None;
            self.pinned_to_bottom = true;
            self.unread_count = 0;
        }

        // Prevent Changes pane from stalling on "Loading diff…" when `ChangesUpdated` clears
        // `loaded_change_diff` or removes the previously selected row.
        if effects.changes_updated
            && let Some(idx) = self.selected_change_index
        {
            let row_still_exists = self.model.changes.rows.iter().any(|r| r.index == idx);
            if !row_still_exists
                || (self.model.loaded_change_diff.is_none() && !self.model.change_diff_loading)
            {
                self.selected_change_index = None;
            }
        }

        if let Some(prefill) = self.model.pending_composer_prefill.take() {
            self.composer_prefill = Some(prefill);
        }

        if let Some(from) = effects.items_changed_from {
            for item in self.model.items.iter_mut().skip(from) {
                match item {
                    DesktopTranscriptItem::ToolCall(card) => {
                        card.expanded = self.expanded_tool_calls.contains(&card.call_id);
                    }
                    DesktopTranscriptItem::AssistantThinking { id, collapsed, .. } => {
                        *collapsed = !self.expanded_thinking_ids.contains(id);
                    }
                    _ => {}
                }
            }
        }

        if !self.pinned_to_bottom && effects.needs_scroll_bump {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }
}

/// Re-export [`DesktopNotice`] and [`ReducerEffects`] and [`SessionModel`] directly from `state`.
pub type NoticePayload = DesktopNotice;
pub use crate::state::reducer::{DesktopNotice as ReducerNotice, ReducerEffects as EventEffects};

#[cfg(test)]
mod tests {
    use medal_protocol::{AgentEvent, TurnId};
    use serde_json::json;

    use super::*;
    use crate::runtime::protocol::ClipboardImageData;

    #[test]
    fn session_view_model_toggles_attachments_unread_and_prefill() {
        let tab_id = TabId::new();
        let mut vm = SessionViewModel::new(tab_id, PathBuf::from("/tmp/ws"));

        // Stage, remove, and take attachments
        vm.push_attachment_pure(AttachmentDraft::File {
            path: PathBuf::from("/tmp/ws/a.rs"),
            display_name: "a.rs".to_owned(),
            byte_len: Some(128),
            mime_type: None,
        });
        vm.push_attachment_pure(AttachmentDraft::ClipboardImage(ClipboardImageData {
            media_type: "image/png".to_owned(),
            bytes: vec![1, 2, 3],
            suggested_name: "clip.png".to_owned(),
        }));
        assert_eq!(vm.attachments.len(), 2);
        let removed = vm.remove_attachment_pure(0);
        assert!(removed.is_some());
        assert_eq!(vm.attachments.len(), 1);
        let taken = vm.take_attachments_pure();
        assert_eq!(taken.len(), 1);
        assert_eq!(vm.attachments, Vec::new());

        // Tool expansion persists across ToolStarted -> ToolFinished
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("c1").unwrap();
        let _ =
            vm.apply_event_at_pure(BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }), 100);
        let _ = vm.apply_event_at_pure(
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: String::new(),
                thinking_delta: "thinking deeply".to_owned(),
            },
            150,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "read_file".to_owned(),
                input: Some(json!({"path": "Cargo.toml"})),
            }),
            200,
        );

        // Toggle thinking at index 0
        assert!(vm.toggle_thinking_expanded_pure(0));
        assert!(matches!(
            &vm.model.items[0],
            DesktopTranscriptItem::AssistantThinking {
                collapsed: false,
                ..
            }
        ));

        // Toggle tool card expanded and confirm ToolFinished preserves expanded=true
        let idx = vm.toggle_tool_expanded_pure(&call_id).expect("tool index");
        assert!(vm.is_tool_expanded(&call_id));
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "ok".to_owned(),
                output: Some("content".to_owned()),
                spill_path: None,
                original_output_bytes: None,
            }),
            300,
        );
        assert!(matches!(
            &vm.model.items[idx],
            DesktopTranscriptItem::ToolCall(card) if card.expanded
        ));

        // Unpinned scroll accumulates unread count; pinning clears it
        vm.set_pinned_to_bottom_pure(false);
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Notice {
                text: "Background update".to_owned(),
                is_error: false,
            },
            400,
        );
        assert_eq!(vm.unread_count, 1);
        vm.set_pinned_to_bottom_pure(true);
        assert_eq!(vm.unread_count, 0);

        // RewindCompleted populates composer_prefill
        let _ = vm.apply_event_at_pure(
            BridgeEvent::RewindCompleted {
                prefill_input: Some("retry prompt".to_owned()),
                restored_files: 1,
            },
            500,
        );
        assert_eq!(
            vm.take_composer_prefill_pure().as_deref(),
            Some("retry prompt")
        );
        assert!(vm.take_composer_prefill_pure().is_none());

        // ChangesUpdated clears stale `selected_change_index` so Changes never stalls on Loading.
        vm.selected_change_index = Some(1);
        let (batch_fx, applied) = vm.apply_events_batch_pure(vec![BridgeEvent::ChangesUpdated {
            from_turn: 1,
            summary: crate::runtime::protocol::ChangesSummaryView::default(),
        }]);
        assert!(applied);
        assert!(batch_fx.changes_updated);
        assert_eq!(vm.selected_change_index, None);
    }
}
