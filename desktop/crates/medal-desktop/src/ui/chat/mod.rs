//! Virtualized GPUI [`ListState`] chat transcript view for Medal Desktop.
//!
//! Renders committed [`DesktopTranscriptItem`] rows and the active
//! [`crate::state::types::StreamingDraft`] tail inside a bottom-aligned [`ListState`] with
//! incremental prefix/suffix splicing, cached Markdown documents keyed by [`MarkdownCacheKey`],
//! smart sticky-to-bottom auto-follow with a floating `↓ Jump to latest` pill, instant tab
//! switching via [`ChatView::set_session`], and a polished empty-state welcome screen.

pub mod message;
pub mod tool_card;

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    Animation, AnimationExt as _, AnyElement, BoxShadow, Context, ElementId, Entity, EventEmitter,
    FontWeight, Image, InteractiveElement as _, IntoElement, ListAlignment, ListOffset, ListState,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, hsla, list, point, pulsating_between, px,
};
use medal_protocol::{SessionId, ToolCallId, TurnId};

use crate::state::SessionViewModel;
use crate::state::reducer::SessionModel;
use crate::state::transcript::format_thinking_label;
use crate::state::types::{DesktopTranscriptItem, ToolCardState, ToolStatus};
use crate::theme::MedalTheme;
use crate::ui::chat::message::{
    reading_column, render_assistant_text, render_compaction_divider, render_retry_banner,
    render_streaming_assistant_text, render_streaming_idle_pulse, render_streaming_thinking_card,
    render_system_notice, render_thinking_card, render_turn_footer, render_user_message,
    try_build_thumbnail_image,
};
use crate::ui::chat::tool_card::{
    SpillOutputState, ToolCardActions, ToolCardRenderContext, read_spill_preview, render_tool_card,
};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, MarkdownCacheKey, chrome};

/// Default pixel overdraw passed to [`ListState::new`] for smooth high-refresh-rate scrolling.
const LIST_OVERDRAW_PX: f32 = 320.0;

/// Events emitted by [`ChatView`] for [`crate::ui::shell::MainShell`] to coordinate actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatViewEvent {
    /// User clicked a starter prompt chip on the empty-state welcome screen.
    StarterPrompt(String),
    /// User requested opening provider authentication onboarding.
    OpenAuthModal,
    /// User clicked a diff/changes affordance to open the Changes inspector drawer.
    OpenChangesInspector,
    /// User clicked `Retry` on a failed, cancelled, or error turn.
    RetryTurn,
}

#[derive(Debug, Clone, Copy)]
struct StarterPromptSpec {
    title: &'static str,
    subtitle: &'static str,
    prompt: &'static str,
}

const STARTER_PROMPTS: [StarterPromptSpec; 4] = [
    StarterPromptSpec {
        title: "Explore architecture",
        subtitle: "Map crates, entry points, and core data flows in this workspace",
        prompt: "Give me a concise architectural overview of this workspace, its main modules, and how data flows between them.",
    },
    StarterPromptSpec {
        title: "Review recent changes",
        subtitle: "Inspect git status, uncommitted diffs, and potential regressions",
        prompt: "Inspect the current git status and uncommitted diff, summarize the changes, and flag any bugs or edge cases.",
    },
    StarterPromptSpec {
        title: "Run tests & diagnose",
        subtitle: "Execute the test suite and pinpoint warnings or failing checks",
        prompt: "Run the workspace test suite and summarize the results, diagnosing any warnings or failures.",
    },
    StarterPromptSpec {
        title: "Audit reliability",
        subtitle: "Find fragile error paths, edge cases, or missing regression tests",
        prompt: "Audit the codebase for the highest-impact reliability improvements, missing tests, or subtle edge cases.",
    },
];

/// Structural O(1) fingerprint for a committed [`DesktopTranscriptItem`] row.
///
/// Allows [`compute_list_sync_action`] to detect exact single-row height mutations (e.g. expanding
/// a tool card, receiving live `ToolProgress`, or loading a spill file) while preserving cached
/// heights on all untouched historical rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommittedRowFingerprint {
    /// Stable monotonic item ID.
    pub item_id: u64,
    /// Variant discriminant tag.
    pub kind_tag: u8,
    /// Primary content byte length or structural metric.
    pub primary_len: usize,
    /// Secondary structural metric (progress/output/diff lengths).
    pub secondary_len: usize,
    /// Packed visual state bits (expanded/collapsed/status/spill state).
    pub state_bits: u64,
}

/// Structural fingerprint for the optional trailing live streaming row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingTailFingerprint {
    /// Active turn ID hash (0 when absent).
    pub turn_hash: u64,
    /// Streaming thinking byte length.
    pub thinking_len: usize,
    /// Streaming markdown byte length.
    pub text_len: usize,
    /// Number of active streaming-args tool cards.
    pub active_tools_count: usize,
    /// Aggregate signature of streaming-args tool cards (lengths & expanded flags).
    pub active_tools_sig: u64,
    /// Retry banner byte length (0 when absent).
    pub retry_banner_len: usize,
    /// Whether the live streaming thinking drawer is currently expanded.
    pub live_thinking_expanded: bool,
    /// Whether the session is actively busy.
    pub is_busy: bool,
}

/// Unified virtual list row fingerprint covering both committed rows and the live streaming tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowFingerprint {
    /// Committed transcript item at `SessionModel::items[ix]`.
    Committed(CommittedRowFingerprint),
    /// Trailing live streaming draft / retry / busy indicator row.
    StreamingTail(StreamingTailFingerprint),
}

/// Minimal [`ListState`] mutation computed by diffing consecutive virtual row snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListSyncAction {
    /// No row changed; skip touching [`ListState`] altogether.
    Noop,
    /// Replace the entire list (e.g. session switch, `SessionOpened`, or emptying the list).
    Reset(usize),
    /// Incrementally re-measure only the minimal modified range `old_range` with `new_count` rows.
    Splice {
        /// Range of old list indices invalidated.
        old_range: Range<usize>,
        /// Number of replacement rows inserted at `old_range.start`.
        new_count: usize,
    },
}

/// Return `true` when `model` should render a trailing live streaming/status row after committed
/// items in [`ListState`].
pub fn has_streaming_tail(model: &SessionModel) -> bool {
    if model.retry_banner.is_some() || !model.streaming.is_empty() {
        return true;
    }
    if model.is_busy {
        let last_is_live_tool = matches!(
            model.items.last(),
            Some(DesktopTranscriptItem::ToolCall(card))
                if matches!(
                    card.status,
                    ToolStatus::Running | ToolStatus::PendingApproval | ToolStatus::StreamingArgs
                )
        );
        return !last_is_live_tool;
    }
    false
}

/// Return total virtual row count (`committed items + optional streaming tail`) for `model`.
pub fn virtual_row_count(model: &SessionModel) -> usize {
    model
        .items
        .len()
        .saturating_add(usize::from(has_streaming_tail(model)))
}

/// Build the virtual row fingerprint list for `model` alongside UI-local spill/thinking state.
pub fn build_row_fingerprints<S: BuildHasher>(
    model: &SessionModel,
    spill_outputs: &HashMap<ToolCallId, SpillOutputState, S>,
    live_thinking_expanded: bool,
) -> Vec<RowFingerprint> {
    let has_tail = has_streaming_tail(model);
    let mut rows = Vec::with_capacity(model.items.len().saturating_add(usize::from(has_tail)));

    for item in &model.items {
        rows.push(RowFingerprint::Committed(fingerprint_committed_item(
            item,
            spill_outputs,
        )));
    }

    if has_tail {
        rows.push(RowFingerprint::StreamingTail(fingerprint_streaming_tail(
            model,
            live_thinking_expanded,
        )));
    }

    rows
}

/// Compute the minimal [`ListSyncAction`] transitioning `prev` virtual rows into `next` rows.
///
/// Forces [`ListSyncAction::Reset`] when the active session changed, when transitioning into/out
/// of an empty list, or when the root committed item ID changed (full transcript hydration).
/// Otherwise uses common-prefix + common-suffix matching so streaming deltas only splice the
/// trailing row and single-card toggles only splice that single row.
pub fn compute_list_sync_action(
    prev: &[RowFingerprint],
    next: &[RowFingerprint],
    force_reset: bool,
) -> ListSyncAction {
    if force_reset || prev.is_empty() != next.is_empty() {
        if prev.is_empty() && next.is_empty() && !force_reset {
            return ListSyncAction::Noop;
        }
        return ListSyncAction::Reset(next.len());
    }

    if let (
        Some(RowFingerprint::Committed(first_prev)),
        Some(RowFingerprint::Committed(first_next)),
    ) = (prev.first(), next.first())
        && first_prev.item_id != first_next.item_id
    {
        return ListSyncAction::Reset(next.len());
    }

    let min_len = prev.len().min(next.len());
    let mut prefix = 0usize;
    while prefix < min_len && prev[prefix] == next[prefix] {
        prefix = prefix.saturating_add(1);
    }

    if prefix == prev.len() && prefix == next.len() {
        return ListSyncAction::Noop;
    }

    let max_suffix = min_len.saturating_sub(prefix);
    let mut suffix = 0usize;
    while suffix < max_suffix && prev[prev.len() - 1 - suffix] == next[next.len() - 1 - suffix] {
        suffix = suffix.saturating_add(1);
    }

    let old_end = prev.len().saturating_sub(suffix);
    let new_count = next.len().saturating_sub(prefix).saturating_sub(suffix);
    ListSyncAction::Splice {
        old_range: prefix..old_end,
        new_count,
    }
}

fn fingerprint_committed_item<S: BuildHasher>(
    item: &DesktopTranscriptItem,
    spill_outputs: &HashMap<ToolCallId, SpillOutputState, S>,
) -> CommittedRowFingerprint {
    match item {
        DesktopTranscriptItem::UserMessage {
            id,
            text,
            attachments,
            ..
        } => CommittedRowFingerprint {
            item_id: *id,
            kind_tag: 1,
            primary_len: text.len(),
            secondary_len: attachments.len(),
            state_bits: 0,
        },
        DesktopTranscriptItem::AssistantThinking {
            id,
            text,
            redacted,
            collapsed,
            ..
        } => CommittedRowFingerprint {
            item_id: *id,
            kind_tag: 2,
            primary_len: text.len(),
            secondary_len: 0,
            state_bits: (u64::from(*redacted) << 1) | u64::from(*collapsed),
        },
        DesktopTranscriptItem::AssistantText { id, markdown, .. } => CommittedRowFingerprint {
            item_id: *id,
            kind_tag: 3,
            primary_len: markdown.len(),
            secondary_len: 0,
            state_bits: 0,
        },
        DesktopTranscriptItem::ToolCall(card) => fingerprint_tool_card(card, spill_outputs),
        DesktopTranscriptItem::TurnFooter {
            id,
            usage,
            duration_ms,
            ..
        } => CommittedRowFingerprint {
            item_id: *id,
            kind_tag: 5,
            primary_len: usize::try_from(usage.total_tokens()).unwrap_or(usize::MAX),
            secondary_len: duration_ms
                .and_then(|d| usize::try_from(d).ok())
                .unwrap_or(0),
            state_bits: 0,
        },
        DesktopTranscriptItem::SystemNotice { id, text, is_error } => CommittedRowFingerprint {
            item_id: *id,
            kind_tag: 6,
            primary_len: text.len(),
            secondary_len: 0,
            state_bits: u64::from(*is_error),
        },
        DesktopTranscriptItem::CompactionDivider {
            id,
            estimated_tokens,
            summary_preview,
            ..
        } => CommittedRowFingerprint {
            item_id: *id,
            kind_tag: 7,
            primary_len: usize::try_from(*estimated_tokens).unwrap_or(usize::MAX),
            secondary_len: summary_preview.as_ref().map_or(0, String::len),
            state_bits: 0,
        },
    }
}

fn fingerprint_tool_card<S: BuildHasher>(
    card: &ToolCardState,
    spill_outputs: &HashMap<ToolCallId, SpillOutputState, S>,
) -> CommittedRowFingerprint {
    let status_bits: u64 = match card.status {
        ToolStatus::StreamingArgs => 0,
        ToolStatus::PendingApproval => 1,
        ToolStatus::Running => 2,
        ToolStatus::Succeeded => 3,
        ToolStatus::Failed => 4,
        ToolStatus::Dropped => 5,
    };
    let (spill_tag, spill_len): (u64, usize) = match spill_outputs.get(&card.call_id) {
        None => (0, 0),
        Some(SpillOutputState::Loading) => (1, 0),
        Some(SpillOutputState::Loaded { content, .. }) => (2, content.len()),
        Some(SpillOutputState::Error(err)) => (3, err.len()),
    };
    let progress_hash = card
        .progress_message
        .as_deref()
        .map_or(0_u64, quick_str_hash);
    let primary_len = card
        .output
        .as_ref()
        .map_or(0, String::len)
        .saturating_add(card.diff_text.as_ref().map_or(0, String::len))
        .saturating_add(card.raw_args.len());
    let secondary_len = card
        .progress_message
        .as_ref()
        .map_or(0, String::len)
        .saturating_add(spill_len)
        .saturating_add(card.added_lines)
        .saturating_add(card.removed_lines);
    let state_bits = (status_bits)
        | (u64::from(card.expanded) << 4)
        | (u64::from(card.is_error) << 5)
        | (spill_tag << 6)
        | ((progress_hash & 0xFFFF_FFFF) << 10);

    CommittedRowFingerprint {
        item_id: card.item_id,
        kind_tag: 4,
        primary_len,
        secondary_len,
        state_bits,
    }
}

fn fingerprint_streaming_tail(
    model: &SessionModel,
    live_thinking_expanded: bool,
) -> StreamingTailFingerprint {
    let mut active_sig = 0_u64;
    for card in &model.streaming.active_tools {
        active_sig = active_sig
            .wrapping_mul(31)
            .wrapping_add(card.item_id)
            .wrapping_add(u64::try_from(card.raw_args.len()).unwrap_or(0))
            .wrapping_add(u64::from(card.expanded) << 24);
    }

    StreamingTailFingerprint {
        turn_hash: model.streaming.turn_id.map_or(0, |t| quick_hash(&t)),
        thinking_len: model.streaming.thinking.len(),
        text_len: model.streaming.text.len(),
        active_tools_count: model.streaming.active_tools.len(),
        active_tools_sig: active_sig,
        retry_banner_len: model.retry_banner.as_ref().map_or(0, String::len),
        live_thinking_expanded,
        is_busy: model.is_busy,
    }
}

fn quick_str_hash(s: &str) -> u64 {
    quick_hash(&s)
}

fn quick_hash<T: Hash>(value: &T) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Virtualized GPUI chat conversation view bound to a [`SessionViewModel`] entity.
pub struct ChatView {
    session: Entity<SessionViewModel>,
    list_state: ListState,
    row_fingerprints: Vec<RowFingerprint>,
    last_session_id: Option<SessionId>,
    pinned_to_bottom: bool,
    scroll_pinned_mirror: Rc<Cell<bool>>,
    live_thinking_expanded: bool,
    active_thinking_start: Option<(TurnId, i64)>,
    thinking_durations_ms: HashMap<u64, u64>,
    markdown_cache_keys: HashMap<u64, MarkdownCacheKey>,
    last_theme_is_dark: bool,
    image_cache: HashMap<(u64, usize), Option<Arc<Image>>>,
    spill_outputs: HashMap<ToolCallId, SpillOutputState>,
    session_generation: u64,
    #[allow(dead_code)]
    session_subscription: Subscription,
}

impl fmt::Debug for ChatView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatView")
            .field("rows", &self.row_fingerprints.len())
            .field("pinned_to_bottom", &self.pinned_to_bottom)
            .field("last_session_id", &self.last_session_id)
            .field("cached_markdown_items", &self.markdown_cache_keys.len())
            .field("cached_images", &self.image_cache.len())
            .field("loaded_spills", &self.spill_outputs.len())
            .finish_non_exhaustive()
    }
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl ChatView {
    /// Construct a new [`ChatView`] observing `session` with bottom-aligned virtualized scrolling.
    pub fn new(
        session: Entity<SessionViewModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_dark = cx.try_global::<MedalTheme>().map_or_else(
            || MedalTheme::for_appearance(window.appearance()).is_dark,
            |t| t.is_dark,
        );

        let spill_outputs = HashMap::new();
        let (initial_rows, last_session_id, initial_pinned) = {
            let vm = session.read(cx);
            let rows = build_row_fingerprints(&vm.model, &spill_outputs, false);
            (rows, vm.model.session_id, vm.pinned_to_bottom)
        };

        let list_state = ListState::new(
            initial_rows.len(),
            ListAlignment::Bottom,
            px(LIST_OVERDRAW_PX),
        );
        let scroll_pinned_mirror = Rc::new(Cell::new(true));

        let weak_self = cx.entity().downgrade();
        let mirror_for_scroll = Rc::clone(&scroll_pinned_mirror);
        list_state.set_scroll_handler(move |ev, _window, cx| {
            let next_pinned = !ev.is_scrolled;
            if mirror_for_scroll.get() != next_pinned {
                mirror_for_scroll.set(next_pinned);
                let weak = weak_self.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.handle_scroll_pin_change(next_pinned, cx);
                    });
                });
            }
        });

        let session_subscription = cx.observe(&session, Self::on_session_changed);

        let mut view = Self {
            session,
            list_state,
            row_fingerprints: initial_rows,
            last_session_id,
            pinned_to_bottom: initial_pinned,
            scroll_pinned_mirror,
            live_thinking_expanded: false,
            active_thinking_start: None,
            thinking_durations_ms: HashMap::new(),
            markdown_cache_keys: HashMap::new(),
            last_theme_is_dark: is_dark,
            image_cache: HashMap::new(),
            spill_outputs,
            session_generation: 1,
            session_subscription,
        };
        view.refresh_markdown_keys(cx);
        view
    }

    /// Rebind this [`ChatView`] to a different workspace tab's [`SessionViewModel`] instantaneously.
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        if self.session == session {
            return;
        }
        self.session = session;
        self.session_subscription = cx.observe(&self.session, Self::on_session_changed);
        self.session_generation = self.session_generation.wrapping_add(1);
        self.clear_ephemeral_caches();

        let (rows, session_id) = {
            let vm = self.session.read(cx);
            (
                build_row_fingerprints(&vm.model, &self.spill_outputs, false),
                vm.model.session_id,
            )
        };
        self.last_session_id = session_id;
        self.row_fingerprints = rows;
        self.list_state.reset(self.row_fingerprints.len());
        self.pinned_to_bottom = true;
        self.scroll_pinned_mirror.set(true);
        self.refresh_markdown_keys(cx);

        let needs_vm_pin_sync = !self.session.read(cx).pinned_to_bottom;
        if needs_vm_pin_sync {
            self.session.update(cx, |vm, cx| {
                vm.set_pinned_to_bottom(true, cx);
            });
        }
        cx.notify();
    }

    /// Return the currently bound [`SessionViewModel`] entity.
    pub fn session(&self) -> &Entity<SessionViewModel> {
        &self.session
    }

    /// Whether sticky-to-bottom auto-follow is currently engaged.
    pub const fn is_pinned_to_bottom(&self) -> bool {
        self.pinned_to_bottom
    }

    /// Current virtual row count rendered inside [`ListState`].
    pub fn row_count(&self) -> usize {
        self.row_fingerprints.len()
    }

    /// Scroll to the newest transcript row, clear unread counts, and re-engage sticky-to-bottom.
    pub fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        let end_ix = self.row_fingerprints.len();
        self.list_state.scroll_to(ListOffset {
            item_ix: end_ix,
            offset_in_item: px(0.0),
        });
        self.pinned_to_bottom = true;
        self.scroll_pinned_mirror.set(true);

        let should_sync_vm = {
            let vm = self.session.read(cx);
            !vm.pinned_to_bottom || vm.unread_count > 0
        };
        if should_sync_vm {
            self.session.update(cx, |vm, cx| {
                vm.set_pinned_to_bottom(true, cx);
            });
        }
        cx.notify();
    }

    fn clear_ephemeral_caches(&mut self) {
        self.live_thinking_expanded = false;
        self.active_thinking_start = None;
        self.thinking_durations_ms.clear();
        self.markdown_cache_keys.clear();
        self.image_cache.clear();
        self.spill_outputs.clear();
    }

    fn handle_scroll_pin_change(&mut self, next_pinned: bool, cx: &mut Context<Self>) {
        if self.pinned_to_bottom == next_pinned {
            return;
        }
        self.pinned_to_bottom = next_pinned;
        let vm_pinned = self.session.read(cx).pinned_to_bottom;
        if vm_pinned != next_pinned {
            self.session.update(cx, |vm, cx| {
                vm.set_pinned_to_bottom(next_pinned, cx);
            });
        }
        cx.notify();
    }

    fn on_session_changed(&mut self, _session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.sync_from_session(cx);
        cx.notify();
    }

    fn sync_from_session(&mut self, cx: &mut Context<Self>) {
        let (
            session_id,
            vm_pinned,
            streaming_thinking_turn,
            has_streaming_thinking,
            last_thinking_id,
        ) = {
            let vm = self.session.read(cx);
            let last_thinking_id = vm.model.items.iter().rev().find_map(|item| match item {
                DesktopTranscriptItem::AssistantThinking { id, .. } => Some(*id),
                _ => None,
            });
            (
                vm.model.session_id,
                vm.pinned_to_bottom,
                vm.model.streaming.turn_id.or(vm.model.active_turn_id),
                !vm.model.streaming.thinking.is_empty(),
                last_thinking_id,
            )
        };

        let session_switched = self.last_session_id != session_id;
        if session_switched {
            self.last_session_id = session_id;
            self.session_generation = self.session_generation.wrapping_add(1);
            self.clear_ephemeral_caches();
        }

        // Capture live thinking block elapsed durations as streaming thinking starts and flushes.
        if has_streaming_thinking {
            if let Some(turn_id) = streaming_thinking_turn {
                let needs_start = self
                    .active_thinking_start
                    .is_none_or(|(prev_turn, _)| prev_turn != turn_id);
                if needs_start {
                    self.active_thinking_start = Some((turn_id, now_unix_ms()));
                }
            }
        } else if let Some((_, started_ms)) = self.active_thinking_start.take() {
            if let Some(item_id) = last_thinking_id
                && let Ok(elapsed) = u64::try_from(now_unix_ms().saturating_sub(started_ms))
            {
                self.thinking_durations_ms.entry(item_id).or_insert(elapsed);
            }
            self.live_thinking_expanded = false;
        }

        let next_rows = {
            let vm = self.session.read(cx);
            build_row_fingerprints(&vm.model, &self.spill_outputs, self.live_thinking_expanded)
        };

        let action = compute_list_sync_action(&self.row_fingerprints, &next_rows, session_switched);
        match action {
            ListSyncAction::Noop => {}
            ListSyncAction::Reset(count) => {
                self.list_state.reset(count);
                self.pinned_to_bottom = true;
                self.scroll_pinned_mirror.set(true);
            }
            ListSyncAction::Splice {
                old_range,
                new_count,
            } => {
                self.list_state.splice(old_range, new_count);
            }
        }

        self.row_fingerprints = next_rows;
        self.refresh_markdown_keys(cx);

        // If the view model forced bottom pinning (e.g. submitting a new prompt while scrolled up),
        // snap the list cleanly back to bottom.
        if vm_pinned && !self.pinned_to_bottom {
            self.pinned_to_bottom = true;
            self.scroll_pinned_mirror.set(true);
            self.list_state.scroll_to(ListOffset {
                item_ix: self.row_fingerprints.len(),
                offset_in_item: px(0.0),
            });
        }
    }

    fn refresh_markdown_keys(&mut self, cx: &mut Context<Self>) {
        let is_dark = self.last_theme_is_dark;
        let vm = self.session.read(cx);
        for item in &vm.model.items {
            if let DesktopTranscriptItem::AssistantText { id, markdown, .. } = item {
                self.markdown_cache_keys
                    .entry(*id)
                    .or_insert_with(|| MarkdownCacheKey::new(markdown, is_dark));
            }
        }
    }

    fn resync_list_only(&mut self, cx: &mut Context<Self>) {
        let next_rows = {
            let vm = self.session.read(cx);
            build_row_fingerprints(&vm.model, &self.spill_outputs, self.live_thinking_expanded)
        };
        let action = compute_list_sync_action(&self.row_fingerprints, &next_rows, false);
        match action {
            ListSyncAction::Noop => {}
            ListSyncAction::Reset(count) => self.list_state.reset(count),
            ListSyncAction::Splice {
                old_range,
                new_count,
            } => self.list_state.splice(old_range, new_count),
        }
        self.row_fingerprints = next_rows;
    }

    fn toggle_live_thinking(&mut self, cx: &mut Context<Self>) {
        self.live_thinking_expanded = !self.live_thinking_expanded;
        self.resync_list_only(cx);
        cx.notify();
    }

    fn load_spill_output(
        &mut self,
        call_id: ToolCallId,
        spill_path: String,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.spill_outputs.get(&call_id),
            Some(SpillOutputState::Loading)
        ) {
            return;
        }
        let session_gen = self.session_generation;
        self.spill_outputs
            .insert(call_id.clone(), SpillOutputState::Loading);
        self.resync_list_only(cx);
        cx.notify();

        let task = cx
            .background_executor()
            .spawn(async move { read_spill_preview(&spill_path) });

        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if this.session_generation != session_gen {
                    return;
                }
                this.spill_outputs.insert(call_id, result);
                this.resync_list_only(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_list_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.resolve_theme(window, cx);
        let committed_len = self.session.read(cx).model.items.len();

        if ix < committed_len {
            self.render_committed_row(ix, &theme, cx)
        } else {
            self.render_streaming_tail_row(&theme, cx)
        }
    }

    fn render_user_message_row(
        &mut self,
        id: u64,
        text: &str,
        attachments: &[crate::state::types::UserAttachmentChip],
        timestamp_ms: i64,
        theme: &MedalTheme,
    ) -> AnyElement {
        let mut thumbs = Vec::with_capacity(attachments.len());
        for (attach_idx, chip) in attachments.iter().enumerate() {
            let cached = if chip.is_image && chip.preview_bytes.is_some() {
                self.image_cache
                    .entry((id, attach_idx))
                    .or_insert_with(|| try_build_thumbnail_image(chip))
                    .clone()
            } else {
                None
            };
            thumbs.push(cached);
        }
        render_user_message(id, text, attachments, &thumbs, timestamp_ms, theme)
    }

    fn render_committed_row(
        &mut self,
        ix: usize,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = {
            let vm = self.session.read(cx);
            vm.model.items.get(ix).cloned()
        };
        let Some(item) = item else {
            return div().into_any_element();
        };

        match item {
            DesktopTranscriptItem::UserMessage {
                id,
                text,
                attachments,
                timestamp_ms,
                ..
            } => self.render_user_message_row(id, &text, &attachments, timestamp_ms, theme),
            DesktopTranscriptItem::AssistantThinking {
                id,
                text,
                redacted,
                collapsed,
                ..
            } => {
                let duration_ms = self.thinking_durations_ms.get(&id).copied();
                let session = self.session.clone();
                let on_toggle = Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                    session.update(cx, |vm, cx| {
                        let _ = vm.toggle_thinking_by_id(id, cx);
                    });
                });
                render_thinking_card(
                    id,
                    &text,
                    redacted,
                    collapsed,
                    duration_ms,
                    theme,
                    Some(on_toggle),
                )
            }
            DesktopTranscriptItem::AssistantText { id, markdown, .. } => {
                self.markdown_cache_keys
                    .entry(id)
                    .or_insert_with(|| MarkdownCacheKey::new(&markdown, theme.is_dark));
                render_assistant_text(id, &markdown, theme)
            }
            DesktopTranscriptItem::ToolCall(card) => self.render_tool_card_row(&card, theme, cx),
            DesktopTranscriptItem::TurnFooter {
                id,
                usage,
                stop_reason,
                duration_ms,
                estimated_cost_usd,
                ..
            } => {
                let weak = cx.entity().downgrade();
                let on_retry = Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                    let _ = weak.update(cx, |_this, cx| {
                        cx.emit(ChatViewEvent::RetryTurn);
                    });
                });
                render_turn_footer(
                    id,
                    usage,
                    stop_reason,
                    duration_ms,
                    estimated_cost_usd,
                    theme,
                    Some(on_retry),
                )
            }
            DesktopTranscriptItem::SystemNotice { id, text, is_error } => {
                let weak = cx.entity().downgrade();
                let on_retry = is_error.then(|| {
                    Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                        let _ = weak.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::RetryTurn);
                        });
                    }) as message::MessageCallback
                });
                render_system_notice(id, &text, is_error, theme, on_retry)
            }
            DesktopTranscriptItem::CompactionDivider {
                estimated_tokens,
                summary_preview,
                ..
            } => render_compaction_divider(estimated_tokens, summary_preview.as_deref(), theme),
        }
    }

    fn render_tool_card_row(
        &self,
        card: &ToolCardState,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (duration_ms, progress_lines) = {
            let vm = self.session.read(cx);
            (
                vm.model.tool_duration_ms(&card.call_id),
                vm.model.tool_progress_lines(&card.call_id).cloned(),
            )
        };
        let spill_state = self.spill_outputs.get(&card.call_id);

        let session = self.session.clone();
        let toggle_call_id = card.call_id.clone();
        let on_toggle = Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
            session.update(cx, |vm, cx| {
                let _ = vm.toggle_tool_expanded(&toggle_call_id, cx);
            });
        });

        let on_load_spill = card.spill_path.clone().map(|spill_path| {
            let weak = cx.entity().downgrade();
            let call_id = card.call_id.clone();
            Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                let _ = weak.update(cx, |this, cx| {
                    this.load_spill_output(call_id.clone(), spill_path.clone(), cx);
                });
            }) as tool_card::ToolCardCallback
        });

        let on_open_changes = (card.has_diff() || card.added_lines > 0 || card.removed_lines > 0)
            .then(|| {
                let weak = cx.entity().downgrade();
                Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                    let _ = weak.update(cx, |_this, cx| {
                        cx.emit(ChatViewEvent::OpenChangesInspector);
                    });
                }) as tool_card::ToolCardCallback
            });

        let ctx = ToolCardRenderContext {
            card,
            duration_ms,
            progress_lines: progress_lines.as_ref(),
            spill_state,
            theme,
        };
        let el = render_tool_card(
            &ctx,
            ToolCardActions {
                on_toggle: Some(on_toggle),
                on_load_spill,
                on_open_changes,
            },
        );
        reading_column(div().w_full().py(px(4.0)).child(el).into_any_element())
    }

    fn render_streaming_tail_row(&self, theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let (retry_banner, streaming, is_busy) = {
            let vm = self.session.read(cx);
            (
                vm.model.retry_banner.clone(),
                vm.model.streaming.clone(),
                vm.model.is_busy,
            )
        };

        let mut col = div().w_full().flex().flex_col();
        let mut rendered_anything = false;

        if let Some(banner) = retry_banner.as_deref() {
            col = col.child(render_retry_banner(banner, theme));
            rendered_anything = true;
        }

        if !streaming.thinking.is_empty() {
            let elapsed_ms = self
                .active_thinking_start
                .map(|(_, start)| start)
                .or(streaming.started_at_ms)
                .and_then(|start| u64::try_from(now_unix_ms().saturating_sub(start)).ok());
            let weak = cx.entity().downgrade();
            let on_toggle = Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                let _ = weak.update(cx, |this, cx| {
                    this.toggle_live_thinking(cx);
                });
            });
            col = col.child(render_streaming_thinking_card(
                &streaming.thinking,
                self.live_thinking_expanded,
                elapsed_ms,
                theme,
                Some(on_toggle),
            ));
            rendered_anything = true;
        }

        if !streaming.text.is_empty() {
            col = col.child(render_streaming_assistant_text(&streaming.text, theme));
            rendered_anything = true;
        }

        for card in &streaming.active_tools {
            col = col.child(self.render_tool_card_row(card, theme, cx));
            rendered_anything = true;
        }

        if !rendered_anything && is_busy {
            let elapsed_ms = streaming
                .started_at_ms
                .and_then(|start| u64::try_from(now_unix_ms().saturating_sub(start)).ok());
            col = col.child(render_streaming_idle_pulse(elapsed_ms, theme));
        }

        col.into_any_element()
    }

    fn render_welcome_screen(&self, theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let brand_header = render_welcome_brand_header(theme);
        let summary_card = self.render_welcome_summary_card(theme, cx);
        let starter_grid = Self::render_starter_prompt_grid(theme, cx);

        let hints_footer = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(14.0))
            .pt(px(4.0))
            .child(hint_pair("⌘P", "Switch model", theme))
            .child(hint_pair("⇧↩", "New line", theme))
            .child(hint_pair("Esc", "Cancel turn", theme));

        div()
            .id("chat-welcome-scroll")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(24.0))
            .py(px(32.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(640.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(20.0))
                    .child(brand_header)
                    .child(summary_card)
                    .child(starter_grid)
                    .child(hints_footer),
            )
            .into_any_element()
    }

    fn render_welcome_summary_card(&self, theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let snapshot = extract_welcome_snapshot(&self.session.read(cx).model);

        let mut badges_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(chrome::pill(
                snapshot.model_summary,
                BadgeTone::Accent,
                theme,
            ))
            .child(chrome::pill(
                snapshot.policy_label,
                BadgeTone::Neutral,
                theme,
            ));

        if snapshot.thinking_label != "disabled" {
            badges_row = badges_row.child(chrome::pill(
                format!("thinking: {}", snapshot.thinking_label),
                BadgeTone::Info,
                theme,
            ));
        }
        if let Some(branch) = snapshot.git_branch {
            badges_row = badges_row.child(chrome::pill(
                format!("⎇ {branch}"),
                BadgeTone::Neutral,
                theme,
            ));
        }

        let mut summary_card = chrome::card_shell(theme)
            .w_full()
            .p(MedalTheme::space_4())
            .gap(MedalTheme::space_2())
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary)
                            .child(SharedString::from(snapshot.workspace_name)),
                    )
                    .child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(SharedString::from(snapshot.workspace_display)),
                    ),
            )
            .child(badges_row);

        if !snapshot.provider_ready {
            summary_card = summary_card.child(Self::render_welcome_auth_callout(theme, cx));
        }

        if snapshot.changes_count > 0 {
            let noun = if snapshot.changes_count == 1 {
                "file"
            } else {
                "files"
            };
            let changes_btn = chrome::button(
                "welcome-open-changes",
                format!("Inspect {} tracked {noun}", snapshot.changes_count),
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|_this, _event, _window, cx| {
                cx.emit(ChatViewEvent::OpenChangesInspector);
            }));
            summary_card =
                summary_card.child(div().w_full().flex().justify_end().child(changes_btn));
        }

        summary_card.into_any_element()
    }

    fn render_welcome_auth_callout(theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let auth_btn = chrome::button(
            "welcome-open-auth",
            "Configure Provider",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|_this, _event, _window, cx| {
            cx.emit(ChatViewEvent::OpenAuthModal);
        }));

        div()
            .w_full()
            .mt(px(4.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.warning_subtle)
            .border_1()
            .border_color(theme.warning.opacity(0.4))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.warning)
                    .child("Provider credentials required before sending a prompt."),
            )
            .child(auth_btn)
            .into_any_element()
    }

    fn render_starter_prompt_grid(theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let mut rows = div().w_full().flex().flex_col().gap(px(10.0));
        for pair in STARTER_PROMPTS.chunks(2) {
            let mut row = div().w_full().flex().flex_row().gap(px(10.0));
            for spec in pair {
                row = row.child(Self::render_starter_chip(*spec, theme, cx));
            }
            rows = rows.child(row);
        }
        rows.into_any_element()
    }

    fn render_starter_chip(
        spec: StarterPromptSpec,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let hover_bg = theme.bg_surface_hover;
        let hover_border = theme.accent_border;
        let active_bg = theme.bg_surface_active;
        let prompt = spec.prompt.to_owned();

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "starter-{}",
                spec.title
            ))))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(13.0))
            .rounded(MedalTheme::radius_lg())
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(theme.border)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).border_color(hover_border))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(move |_this, _event, _window, cx| {
                cx.emit(ChatViewEvent::StarterPrompt(prompt.clone()));
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary)
                            .child(spec.title),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.accent)
                            .child("↗"),
                    ),
            )
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_secondary)
                    .child(spec.subtitle),
            )
            .into_any_element()
    }

    fn render_jump_to_latest_pill(
        unread_count: usize,
        is_busy: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let border_color = if is_busy || unread_count > 0 {
            theme.accent_border
        } else {
            theme.border_strong
        };
        let shadow_color = if theme.is_dark {
            hsla(0.0, 0.0, 0.0, 0.45)
        } else {
            hsla(0.0, 0.0, 0.0, 0.14)
        };

        let mut pill = div()
            .id("chat-jump-to-latest")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.0))
            .px(px(14.0))
            .py(px(7.0))
            .rounded_full()
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(border_color)
            .shadow(vec![BoxShadow {
                color: shadow_color,
                offset: point(px(0.0), px(4.0)),
                blur_radius: px(12.0),
                spread_radius: px(0.0),
            }])
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.jump_to_latest(cx);
            }));

        if is_busy {
            let dot_color = theme.accent;
            pill = pill.child(
                div()
                    .size(px(7.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(dot_color)
                    .with_animation(
                        "jump-latest-live-dot",
                        Animation::new(Duration::from_millis(1100))
                            .repeat()
                            .with_easing(pulsating_between(0.30, 1.0)),
                        move |el, delta| el.bg(dot_color.opacity(delta)),
                    ),
            );
        }

        pill = pill.child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .whitespace_nowrap()
                .child("↓ Jump to latest"),
        );

        if unread_count > 0 {
            let badge_text = if unread_count > 99 {
                "99+".to_owned()
            } else {
                unread_count.to_string()
            };
            pill = pill.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(theme.accent)
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_inverse)
                    .child(SharedString::from(badge_text)),
            );
        }

        div()
            .absolute()
            .bottom(px(16.0))
            .right(px(24.0))
            .child(pill)
            .into_any_element()
    }

    fn resolve_theme(&mut self, window: &Window, cx: &mut Context<Self>) -> MedalTheme {
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(|| MedalTheme::for_appearance(window.appearance()));
        if theme.is_dark != self.last_theme_is_dark {
            self.last_theme_is_dark = theme.is_dark;
            self.markdown_cache_keys.clear();
            self.refresh_markdown_keys(cx);
        }
        theme
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.resolve_theme(window, cx);
        let (unread_count, is_busy) = {
            let vm = self.session.read(cx);
            (vm.unread_count, vm.model.is_busy)
        };

        let mut stage = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.bg_canvas)
            .text_color(theme.text_primary)
            .font_family(MedalTheme::ui_font());

        if self.row_fingerprints.is_empty() {
            return stage.child(self.render_welcome_screen(&theme, cx));
        }

        let view = cx.entity();
        let transcript_list = list(self.list_state.clone(), move |ix, window, cx| {
            view.update(cx, |this, cx| this.render_list_row(ix, window, cx))
        })
        .size_full()
        .pt(px(12.0))
        .pb(px(28.0));

        stage = stage.child(transcript_list);

        if !self.pinned_to_bottom {
            stage = stage.child(Self::render_jump_to_latest_pill(
                unread_count,
                is_busy,
                &theme,
                cx,
            ));
        }

        stage
    }
}

struct WelcomeSnapshot {
    workspace_display: String,
    workspace_name: String,
    git_branch: Option<String>,
    model_summary: String,
    policy_label: String,
    thinking_label: String,
    provider_ready: bool,
    changes_count: usize,
}

fn extract_welcome_snapshot(m: &SessionModel) -> WelcomeSnapshot {
    let workspace_name = m
        .workspace_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Workspace")
        .to_owned();
    let workspace_display = concise_workspace_path(&m.workspace_root);
    let model_summary = match (m.provider_id.trim(), m.model_id.trim()) {
        ("", "") => "No model configured".to_owned(),
        ("", model) => model.to_owned(),
        (provider, "") => provider.to_owned(),
        (provider, model) => format!("{provider} / {model}"),
    };
    WelcomeSnapshot {
        workspace_display,
        workspace_name,
        git_branch: m.git_branch.clone(),
        model_summary,
        policy_label: format!("{:?}", m.policy_mode),
        thinking_label: format_thinking_label(&m.thinking),
        provider_ready: m.provider_ready,
        changes_count: m.changes.rows.len(),
    }
}

fn render_welcome_brand_header(theme: &MedalTheme) -> AnyElement {
    let emblem = div()
        .size(px(46.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(12.0))
        .bg(theme.accent_subtle)
        .border_1()
        .border_color(theme.accent_border)
        .text_size(px(20.0))
        .text_color(theme.accent)
        .child("◆");

    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.0))
        .child(emblem)
        .child(
            div()
                .text_size(px(22.0))
                .font_weight(FontWeight::BOLD)
                .text_color(theme.text_primary)
                .child("Medal"),
        )
        .child(
            div()
                .text_size(MedalTheme::text_sm())
                .text_color(theme.text_secondary)
                .child("Local-first agentic coding workbench"),
        )
        .into_any_element()
}

fn hint_pair(keys: &'static str, label: &'static str, theme: &MedalTheme) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .child(chrome::kbd_hint(keys, theme))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(label),
        )
        .into_any_element()
}

fn concise_workspace_path(path: &Path) -> String {
    let raw = path.display().to_string();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = raw.strip_prefix(&home)
    {
        if rest.is_empty() {
            return "~".to_owned();
        }
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    raw
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use medal_protocol::{AgentEvent, StopReason, TokenUsage, TurnId};
    use serde_json::json;

    use super::*;
    use crate::runtime::protocol::BridgeEvent;
    use crate::state::types::TabId;

    #[test]
    fn virtual_row_count_and_streaming_tail_track_turn_lifecycle() {
        let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/medal-ws"));
        assert!(!has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 0);

        // User submits a prompt -> 1 committed row, no streaming tail yet.
        let _ = vm.submit_user_prompt_pure("Explain list sync".to_owned(), &[], 1_000);
        assert!(!has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 1);

        // Turn starts -> busy idle pulse adds streaming tail.
        let turn_id = TurnId::new();
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_050,
        );
        assert!(has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 2);

        // Streaming text deltas keep the same virtual row count (tail re-measured in place).
        let _ = vm.apply_event_at_pure(
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "Hello ".to_owned(),
                thinking_delta: String::new(),
            },
            1_100,
        );
        assert!(has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 2);

        // ToolStarted flushes text into committed items and appends a Running ToolCall card;
        // because the last committed item is a Running tool card, no redundant idle tail is added.
        let call_id = ToolCallId::new("call_1").expect("valid tool call id");
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "read_file".to_owned(),
                input: Some(json!({"path": "Cargo.toml"})),
            }),
            1_200,
        );
        assert!(!has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 3);

        // ToolFinished while turn is still busy brings back the subtle busy tail until reply arrives.
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id,
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "ok".to_owned(),
                output: Some("[workspace]".to_owned()),
                spill_path: None,
                original_output_bytes: None,
            }),
            1_300,
        );
        assert!(has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 4);

        // TurnCompleted removes streaming tail and appends TurnFooter.
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnCompleted {
                turn_id,
                usage: TokenUsage {
                    input_tokens: 100,
                    output_tokens: 40,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            }),
            1_400,
        );
        assert!(!has_streaming_tail(&vm.model));
        assert_eq!(virtual_row_count(&vm.model), 4);
    }

    #[test]
    fn compute_list_sync_action_only_splices_streaming_tail_during_deltas() {
        let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/medal-ws"));
        let spills = HashMap::new();

        let _ = vm.submit_user_prompt_pure("Hi".to_owned(), &[], 1_000);
        let turn_id = TurnId::new();
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_010,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "Chunk 1".to_owned(),
                thinking_delta: String::new(),
            },
            1_020,
        );
        let snap1 = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(snap1.len(), 2);

        // Another streaming delta must ONLY splice index 1..2 -> 1 (leaving historical index 0 cached).
        let _ = vm.apply_event_at_pure(
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: " Chunk 2".to_owned(),
                thinking_delta: String::new(),
            },
            1_040,
        );
        let snap2 = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(
            compute_list_sync_action(&snap1, &snap2, false),
            ListSyncAction::Splice {
                old_range: 1..2,
                new_count: 1,
            }
        );

        // Identical snapshot produces Noop.
        assert_eq!(
            compute_list_sync_action(&snap2, &snap2, false),
            ListSyncAction::Noop
        );
    }

    #[test]
    fn compute_list_sync_action_isolates_single_historical_toggle_and_spill_load() {
        let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/medal-ws"));
        let mut spills = HashMap::new();

        let _ = vm.submit_user_prompt_pure("Run check".to_owned(), &[], 1_000);
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("c_edit").expect("valid call id");
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_010,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: String::new(),
                thinking_delta: "checking files".to_owned(),
            },
            1_020,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "shell_exec".to_owned(),
                input: Some(json!({"command": "cargo test"})),
            }),
            1_030,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolFinished {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "shell_exec".to_owned(),
                is_error: false,
                output_preview: "passed".to_owned(),
                output: Some("test ok".to_owned()),
                spill_path: Some("/tmp/spill.log".to_owned()),
                original_output_bytes: Some(50_000),
            }),
            1_040,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnCompleted {
                turn_id,
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            }),
            1_050,
        );
        // Committed items: 0=UserMessage, 1=AssistantThinking, 2=ToolCall, 3=TurnFooter.
        let base = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(base.len(), 4);

        // Expanding thinking block at index 1 splices ONLY 1..2 -> 1!
        assert!(vm.toggle_thinking_expanded_pure(1));
        let after_thinking = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(
            compute_list_sync_action(&base, &after_thinking, false),
            ListSyncAction::Splice {
                old_range: 1..2,
                new_count: 1,
            }
        );

        // Expanding tool card at index 2 splices ONLY 2..3 -> 1!
        let _ = vm.toggle_tool_expanded_pure(&call_id);
        let after_tool = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(
            compute_list_sync_action(&after_thinking, &after_tool, false),
            ListSyncAction::Splice {
                old_range: 2..3,
                new_count: 1,
            }
        );

        // Loading spill preview for index 2 splices ONLY 2..3 -> 1!
        spills.insert(
            call_id,
            SpillOutputState::Loaded {
                content: "full spill content".to_owned(),
                total_bytes: 18,
                capped: false,
            },
        );
        let after_spill = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(
            compute_list_sync_action(&after_tool, &after_spill, false),
            ListSyncAction::Splice {
                old_range: 2..3,
                new_count: 1,
            }
        );
    }

    #[test]
    fn compute_list_sync_action_resets_on_session_switch_or_empty_transition() {
        let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/medal-ws"));
        let spills = HashMap::new();
        let empty = build_row_fingerprints(&vm.model, &spills, false);

        let _ = vm.submit_user_prompt_pure("Hello".to_owned(), &[], 1_000);
        let non_empty = build_row_fingerprints(&vm.model, &spills, false);

        assert_eq!(
            compute_list_sync_action(&empty, &non_empty, false),
            ListSyncAction::Reset(1)
        );
        assert_eq!(
            compute_list_sync_action(&non_empty, &empty, false),
            ListSyncAction::Reset(0)
        );
        assert_eq!(
            compute_list_sync_action(&non_empty, &non_empty, true),
            ListSyncAction::Reset(1)
        );
    }

    #[test]
    fn step_retry_and_markdown_cache_keys_behave_deterministically() {
        let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/medal-ws"));
        let spills = HashMap::new();

        let _ = vm.submit_user_prompt_pure("Fix bug".to_owned(), &[], 1_000);
        let turn_id = TurnId::new();
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_010,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::StreamBatch {
                turn_id,
                text_delta: "Partial prose".to_owned(),
                thinking_delta: String::new(),
            },
            1_020,
        );
        let before_retry = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(before_retry.len(), 2);

        // StepRetry clears partial text and activates retry banner in the trailing row only.
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::StepRetry {
                turn_id,
                attempt: 1,
                max_attempts: 3,
                reason: "rate limit".to_owned(),
                delay_ms: 1_500,
            }),
            1_030,
        );
        let after_retry = build_row_fingerprints(&vm.model, &spills, false);
        assert_eq!(after_retry.len(), 2);
        assert_eq!(
            compute_list_sync_action(&before_retry, &after_retry, false),
            ListSyncAction::Splice {
                old_range: 1..2,
                new_count: 1,
            }
        );

        // MarkdownCacheKey stays identical for unchanged historical markdown and distinguishes themes.
        let dark_a = MarkdownCacheKey::new("```rust\nfn main() {}\n```", true);
        let dark_b = MarkdownCacheKey::new("```rust\nfn main() {}\n```", true);
        let light = MarkdownCacheKey::new("```rust\nfn main() {}\n```", false);
        assert_eq!(dark_a, dark_b);
        assert_ne!(dark_a, light);
    }
}
