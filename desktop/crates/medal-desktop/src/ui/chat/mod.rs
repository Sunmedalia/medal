//! Virtualized GPUI [`ListState`] chat transcript view for Medal Desktop.
//!
//! Renders committed [`DesktopTranscriptItem`] rows and the active
//! [`crate::state::types::StreamingDraft`] tail inside a bottom-aligned [`ListState`] with
//! incremental prefix/suffix splicing, cached Markdown documents keyed by
//! [`crate::ui::primitives::MarkdownCacheKey`],
//! smart sticky-to-bottom auto-follow with a floating `↓ Jump to latest` pill, instant tab
//! switching via [`ChatView::set_session`], and a polished empty-state welcome screen.

pub mod message;
pub mod tool_card;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, App, AppContext as _, BoxShadow, Context, ElementId, Entity, EventEmitter,
    FontWeight, Image, InteractiveElement as _, IntoElement, ListAlignment, ListOffset, ListState,
    ParentElement as _, Render, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, hsla, list, point, px,
};
use medal_protocol::{PolicyMode, SessionId, StopReason, ToolCallId, TurnId};

use crate::state::SessionViewModel;
use crate::state::reducer::SessionModel;
use crate::state::types::{DesktopTranscriptItem, ToolCardState, ToolStatus};
use crate::theme::MedalTheme;
use crate::ui::chat::message::{
    reading_column, render_assistant_text, render_compaction_divider, render_retry_banner,
    render_streaming_assistant_text, render_streaming_idle_pulse, render_streaming_thinking_card,
    render_system_notice, render_thinking_card, render_turn_footer, render_user_message,
    try_build_thumbnail_image,
};
use crate::ui::chat::tool_card::{
    SpillOutputState, ToolCardActions, ToolCardRenderContext, format_tool_args_pretty,
    read_spill_preview, render_tool_card,
};
use crate::ui::primitives::diff_view::DiffExpandHandler;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::markdown::parse_streaming_markdown_cached;
use crate::ui::primitives::pulse::{PulseCaret, PulseDot};
use crate::ui::primitives::{ButtonSize, ButtonVariant, chrome};

/// Default pixel overdraw passed to [`ListState::new`] for smooth high-refresh-rate scrolling.
const LIST_OVERDRAW_PX: f32 = 320.0;

/// Maximum decoded image thumbnails retained in [`ChatView`]'s LRU cache.
const MAX_IMAGE_CACHE_ENTRIES: usize = 24;

/// Maximum loaded spill-output previews retained in [`ChatView`]'s LRU cache.
const MAX_SPILL_CACHE_ENTRIES: usize = 8;

/// Maximum combined UTF-8 byte budget (`2 MiB`) for cached spill-output previews.
const MAX_SPILL_CACHE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum historical thinking durations retained in [`ChatView`]'s LRU cache.
const MAX_THINKING_DURATION_ENTRIES: usize = 256;

/// Maximum cached pretty-printed expanded tool argument strings retained in [`ChatView`].
const MAX_ARGS_CACHE_ENTRIES: usize = 64;

/// Maximum combined UTF-8 byte budget (`512 KiB`) for cached pretty-printed tool arguments.
const MAX_ARGS_CACHE_BYTES: usize = 512 * 1024;

type ArgsCacheKey = (u64, bool, usize, bool);
type ImageCache = BoundedLru<(u64, usize), Option<Arc<Image>>>;
type ArgsCache = BoundedLru<ArgsCacheKey, Option<Arc<str>>>;

/// Copyable snapshot of the `SessionViewModel` slices observed by [`ChatView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObservedSessionMeta {
    session_id: Option<SessionId>,
    hydration_generation: u64,
    transcript_rev: u64,
    streaming_rev: u64,
    unread_count: usize,
    vm_pinned: bool,
    provider_ready: bool,
    policy_mode: PolicyMode,
    is_busy: bool,
    rewind_points_len: usize,
}

impl ObservedSessionMeta {
    fn capture(vm: &SessionViewModel) -> Self {
        let revs = vm.revisions();
        Self {
            session_id: vm.model.session_id,
            hydration_generation: vm.model.hydration_generation,
            transcript_rev: revs.transcript,
            streaming_rev: revs.streaming,
            unread_count: vm.unread_count,
            vm_pinned: vm.pinned_to_bottom,
            provider_ready: vm.model.provider_ready,
            policy_mode: vm.model.policy_mode,
            is_busy: vm.model.is_busy,
            rewind_points_len: vm.model.rewind_points.len(),
        }
    }
}

/// Compact bounded LRU cache supporting both entry-count and optional byte-budget eviction.
struct BoundedLru<K, V> {
    entries: HashMap<K, (V, usize, u64)>,
    clock: u64,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: Option<usize>,
}

impl<K: Eq + Hash + Clone, V> BoundedLru<K, V> {
    fn new(max_entries: usize, max_bytes: Option<usize>) -> Self {
        Self {
            entries: HashMap::new(),
            clock: 0,
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes,
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(v, _, _)| v)
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        if self.entries.contains_key(key) {
            self.clock = self.clock.wrapping_add(1);
            let tick = self.clock;
            if let Some((v, _, last_used)) = self.entries.get_mut(key) {
                *last_used = tick;
                return Some(v);
            }
        }
        None
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some((_, prev_bytes, _)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev_bytes);
        }
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(key, (value, bytes, tick));
        self.evict_if_needed();
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        self.clock = 0;
    }

    fn evict_if_needed(&mut self) {
        while self.entries.len() > self.max_entries
            || self
                .max_bytes
                .is_some_and(|cap| self.total_bytes > cap && self.entries.len() > 1)
        {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, _, tick))| *tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, removed_bytes, _)) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
            } else {
                break;
            }
        }
    }
}

fn spill_entry_bytes(state: &SpillOutputState) -> usize {
    match state {
        SpillOutputState::Loading => 0,
        SpillOutputState::Loaded { content, .. } => content.len(),
        SpillOutputState::Error(err) => err.len(),
    }
}

fn collect_turn_indices(items: &[DesktopTranscriptItem]) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter_map(|(ix, item)| {
            matches!(item, DesktopTranscriptItem::UserMessage { .. }).then_some(ix)
        })
        .collect()
}

/// Events emitted by [`ChatView`] for [`crate::ui::shell::MainShell`] to coordinate actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatViewEvent {
    /// User clicked a starter prompt pill on the empty-state welcome canvas.
    StarterPrompt(String),
    /// User clicked the inline setup CTA to open Settings -> Models & Providers.
    OpenModelsSettings,
    /// User clicked a diff/changes affordance to open the Changes inspector drawer.
    OpenChangesInspector,
    /// User clicked `Retry` on a failed, cancelled, or error turn.
    RetryTurn,
    /// Copy the prompt to the editor without moving the session head.
    Edit(String),
    /// Branch before a user entry, optionally after confirming file restoration.
    Rewind(medal_protocol::EntryId, bool),
}

#[derive(Debug, Clone, Copy)]
struct StarterPromptSpec {
    icon: IconName,
    label: &'static str,
    prompt: &'static str,
}

const STARTER_PROMPTS: [StarterPromptSpec; 4] = [
    StarterPromptSpec {
        icon: IconName::Search,
        label: "Explore codebase",
        prompt: "Give me a concise overview of this workspace, its main modules, and entry points.",
    },
    StarterPromptSpec {
        icon: IconName::FileDiff,
        label: "Review changes",
        prompt: "Inspect git status and uncommitted diffs, summarize the changes, and flag any bugs.",
    },
    StarterPromptSpec {
        icon: IconName::Play,
        label: "Run tests",
        prompt: "Run the workspace test suite and summarize any warnings or failures.",
    },
    StarterPromptSpec {
        icon: IconName::AlertTriangle,
        label: "Find bugs",
        prompt: "Audit this codebase for subtle bugs, fragile error paths, or missing regression tests.",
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
    build_row_fingerprints_with_lookup(
        model,
        |call_id| spill_outputs.get(call_id),
        None,
        live_thinking_expanded,
    )
}

fn build_row_fingerprints_with_lookup<'a>(
    model: &SessionModel,
    spill_lookup: impl Fn(&ToolCallId) -> Option<&'a SpillOutputState>,
    expanded_diffs: Option<&HashSet<u64>>,
    live_thinking_expanded: bool,
) -> Vec<RowFingerprint> {
    let has_tail = has_streaming_tail(model);
    let mut rows = Vec::with_capacity(model.items.len().saturating_add(usize::from(has_tail)));

    for item in &model.items {
        rows.push(RowFingerprint::Committed(fingerprint_committed_item(
            item,
            model,
            &spill_lookup,
            expanded_diffs,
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

fn fingerprint_committed_item<'a>(
    item: &DesktopTranscriptItem,
    model: &SessionModel,
    spill_lookup: &impl Fn(&ToolCallId) -> Option<&'a SpillOutputState>,
    expanded_diffs: Option<&HashSet<u64>>,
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
        DesktopTranscriptItem::ToolCall(card) => fingerprint_tool_card(
            card,
            model.tool_progress_lines(&card.call_id),
            spill_lookup(&card.call_id),
            expanded_diffs.is_some_and(|set| set.contains(&card.item_id)),
        ),
        DesktopTranscriptItem::TurnFooter {
            id,
            usage,
            stop_reason,
            duration_ms,
            estimated_cost_usd,
            ..
        } => {
            let stop_bits: u64 = match stop_reason {
                StopReason::EndTurn => 1,
                StopReason::ToolUse => 2,
                StopReason::MaxTokens => 3,
                StopReason::MaxSteps => 4,
                StopReason::PauseTurn => 5,
                StopReason::Refusal => 6,
                StopReason::Failed => 7,
                StopReason::Cancelled => 8,
                _ => 9,
            };
            let cost_bits = estimated_cost_usd.map_or(0_u64, |c| (c.to_bits() & 0xFFFF_FFFF) << 8);
            CommittedRowFingerprint {
                item_id: *id,
                kind_tag: 5,
                primary_len: usize::try_from(usage.total_tokens()).unwrap_or(usize::MAX),
                secondary_len: duration_ms
                    .and_then(|d| usize::try_from(d).ok())
                    .unwrap_or(0),
                state_bits: stop_bits | cost_bits,
            }
        }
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

fn fingerprint_tool_card(
    card: &ToolCardState,
    progress_lines: Option<&VecDeque<String>>,
    spill_state: Option<&SpillOutputState>,
    diff_expanded: bool,
) -> CommittedRowFingerprint {
    let status_bits: u64 = match card.status {
        ToolStatus::StreamingArgs => 0,
        ToolStatus::PendingApproval => 1,
        ToolStatus::Running => 2,
        ToolStatus::Succeeded => 3,
        ToolStatus::Failed => 4,
        ToolStatus::Dropped => 5,
    };
    let (spill_tag, spill_len): (u64, usize) = match spill_state {
        None => (0, 0),
        Some(SpillOutputState::Loading) => (1, 0),
        Some(SpillOutputState::Loaded { content, .. }) => (2, content.len()),
        Some(SpillOutputState::Error(err)) => (3, err.len()),
    };
    let progress_lines_len = progress_lines.map_or(0, VecDeque::len);
    let progress_tail_hash = progress_lines
        .and_then(VecDeque::back)
        .map_or(0_u64, |s| quick_str_hash(s));
    let progress_hash = card
        .progress_message
        .as_deref()
        .map_or(0_u64, quick_str_hash)
        ^ progress_tail_hash.rotate_left(13);
    let primary_len = card
        .effective_output()
        .map_or(0, str::len)
        .saturating_add(card.diff_text.as_ref().map_or(0, String::len))
        .saturating_add(card.raw_args.len());
    let secondary_len = card
        .progress_message
        .as_ref()
        .map_or(0, String::len)
        .saturating_add(progress_lines_len)
        .saturating_add(spill_len)
        .saturating_add(card.added_lines)
        .saturating_add(card.removed_lines);
    let state_bits = (status_bits)
        | (u64::from(card.expanded) << 4)
        | (u64::from(card.is_error) << 5)
        | (spill_tag << 6)
        | (u64::from(diff_expanded) << 9)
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

/// Persisted messages carry IDs. Live submissions are optimistic until the next
/// snapshot, so only accept a matching prompt at the same turn ordinal.
fn checkpoint_for_row(model: &SessionModel, ix: usize) -> Option<&medal_core::RewindPoint> {
    let DesktopTranscriptItem::UserMessage { entry_id, text, .. } = model.items.get(ix)? else {
        return None;
    };
    if let Some(id) = entry_id {
        return model.rewind_points.iter().find(|p| p.user_entry_id == *id);
    }
    let ordinal = model.items[..ix]
        .iter()
        .filter(|item| matches!(item, DesktopTranscriptItem::UserMessage { .. }))
        .count();
    let trimmed = text.trim();
    model.rewind_points.get(ordinal).filter(|p| {
        let raw = p.raw_input.trim();
        raw == trimmed
            || (!trimmed.is_empty()
                && raw.starts_with(trimmed)
                && raw[trimmed.len()..]
                    .trim_start()
                    .starts_with("<attached_workspace_context>"))
            || (trimmed.starts_with("Code review:") && raw.contains("```diff"))
    })
}

/// Virtualized GPUI chat conversation view bound to a [`SessionViewModel`] entity.
pub struct ChatView {
    session: Entity<SessionViewModel>,
    list_state: ListState,
    row_fingerprints: Vec<RowFingerprint>,
    turn_indices: Vec<usize>,
    last_meta: ObservedSessionMeta,
    pinned_to_bottom: bool,
    scroll_pinned_mirror: Rc<Cell<bool>>,
    live_thinking_expanded: bool,
    active_thinking_start: Option<(TurnId, i64)>,
    thinking_durations_ms: BoundedLru<u64, u64>,
    last_theme_is_dark: bool,
    image_cache: RefCell<ImageCache>,
    spill_outputs: BoundedLru<ToolCallId, SpillOutputState>,
    args_cache: RefCell<ArgsCache>,
    expanded_diff_ids: HashSet<u64>,
    streaming_caret: Entity<PulseCaret>,
    streaming_dot: Entity<PulseDot>,
    jump_latest_dot: Entity<PulseDot>,
    tool_pulse_dots: HashMap<u64, Entity<PulseDot>>,
    session_generation: u64,
    pub(super) preview: Option<usize>,
    #[allow(dead_code)]
    session_subscription: Subscription,
}

impl fmt::Debug for ChatView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatView")
            .field("rows", &self.row_fingerprints.len())
            .field("pinned_to_bottom", &self.pinned_to_bottom)
            .field("last_session_id", &self.last_meta.session_id)
            .field(
                "last_hydration_generation",
                &self.last_meta.hydration_generation,
            )
            .field("cached_images", &self.image_cache.borrow().len())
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
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(|| MedalTheme::for_appearance(window.appearance()));

        let spill_outputs = BoundedLru::new(MAX_SPILL_CACHE_ENTRIES, Some(MAX_SPILL_CACHE_BYTES));
        let (initial_rows, turn_indices, last_meta) = {
            let vm = session.read(cx);
            let rows = build_row_fingerprints_with_lookup(
                &vm.model,
                |id| spill_outputs.peek(id),
                None,
                false,
            );
            (
                rows,
                collect_turn_indices(&vm.model.items),
                ObservedSessionMeta::capture(vm),
            )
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

        let streaming_caret = cx.new(|_cx| PulseCaret::new(theme.accent, false));
        let streaming_dot = cx.new(|_cx| PulseDot::new(theme.accent, px(7.0), false));
        let jump_latest_dot = cx.new(|_cx| PulseDot::new(theme.accent, px(7.0), false));
        let session_subscription = cx.observe(&session, Self::on_session_changed);

        let mut view = Self {
            session,
            list_state,
            row_fingerprints: initial_rows,
            turn_indices,
            pinned_to_bottom: last_meta.vm_pinned,
            last_meta,
            scroll_pinned_mirror,
            live_thinking_expanded: false,
            active_thinking_start: None,
            thinking_durations_ms: BoundedLru::new(MAX_THINKING_DURATION_ENTRIES, None),
            last_theme_is_dark: theme.is_dark,
            image_cache: RefCell::new(BoundedLru::new(MAX_IMAGE_CACHE_ENTRIES, None)),
            spill_outputs,
            args_cache: RefCell::new(BoundedLru::new(
                MAX_ARGS_CACHE_ENTRIES,
                Some(MAX_ARGS_CACHE_BYTES),
            )),
            expanded_diff_ids: HashSet::new(),
            streaming_caret,
            streaming_dot,
            jump_latest_dot,
            tool_pulse_dots: HashMap::new(),
            session_generation: 1,
            preview: None,
            session_subscription,
        };
        view.sync_pulse_entities(&theme, cx);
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
        self.clear_ephemeral_caches(cx);

        let (rows, turn_indices, meta) = {
            let vm = self.session.read(cx);
            (
                build_row_fingerprints_with_lookup(
                    &vm.model,
                    |id| self.spill_outputs.peek(id),
                    Some(&self.expanded_diff_ids),
                    false,
                ),
                collect_turn_indices(&vm.model.items),
                ObservedSessionMeta::capture(vm),
            )
        };
        self.last_meta = meta;
        self.turn_indices = turn_indices;
        self.row_fingerprints = rows;
        self.list_state.reset(self.row_fingerprints.len());
        self.pinned_to_bottom = true;
        self.last_meta.vm_pinned = true;
        self.scroll_pinned_mirror.set(true);

        let needs_vm_pin_sync = !self.session.read(cx).pinned_to_bottom;
        if needs_vm_pin_sync {
            self.session.update(cx, |vm, cx| {
                vm.set_pinned_to_bottom(true, cx);
            });
        }
        let theme = self.current_theme(cx);
        self.sync_pulse_entities(&theme, cx);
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
        self.last_meta.vm_pinned = true;
        self.last_meta.unread_count = 0;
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
        let theme = self.current_theme(cx);
        self.sync_pulse_entities(&theme, cx);
        cx.notify();
    }

    fn clear_ephemeral_caches(&mut self, cx: &mut Context<Self>) {
        self.preview = None;
        self.live_thinking_expanded = false;
        self.active_thinking_start = None;
        self.thinking_durations_ms.clear();
        self.image_cache.borrow_mut().clear();
        self.spill_outputs.clear();
        self.args_cache.borrow_mut().clear();
        self.expanded_diff_ids.clear();
        for dot in self.tool_pulse_dots.values() {
            dot.update(cx, |d, cx| d.set_active(false, cx));
        }
        self.tool_pulse_dots.clear();
    }

    fn handle_scroll_pin_change(&mut self, next_pinned: bool, cx: &mut Context<Self>) {
        if self.pinned_to_bottom == next_pinned {
            return;
        }
        self.pinned_to_bottom = next_pinned;
        self.last_meta.vm_pinned = next_pinned;
        let vm_pinned = self.session.read(cx).pinned_to_bottom;
        if vm_pinned != next_pinned {
            self.session.update(cx, |vm, cx| {
                vm.set_pinned_to_bottom(next_pinned, cx);
            });
        }
        let theme = self.current_theme(cx);
        self.sync_pulse_entities(&theme, cx);
        cx.notify();
    }

    fn on_session_changed(&mut self, _session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        if self.sync_from_session(cx) {
            cx.notify();
        }
    }

    fn sync_from_session(&mut self, cx: &mut Context<Self>) -> bool {
        let next = ObservedSessionMeta::capture(self.session.read(cx));
        if next == self.last_meta {
            return false;
        }

        let prev = self.last_meta;
        self.last_meta = next;

        let session_switched = prev.session_id != next.session_id
            || prev.hydration_generation != next.hydration_generation;
        let transcript_changed = prev.transcript_rev != next.transcript_rev;
        let streaming_changed = prev.streaming_rev != next.streaming_rev;
        let busy_changed = prev.is_busy != next.is_busy;

        if session_switched {
            self.session_generation = self.session_generation.wrapping_add(1);
            self.clear_ephemeral_caches(cx);
        }

        let mut list_mutated = false;
        if session_switched || transcript_changed || streaming_changed || busy_changed {
            let (streaming_thinking_turn, has_streaming_thinking, last_thinking_id) = {
                let vm = self.session.read(cx);
                let last_thinking_id = vm.model.items.iter().rev().find_map(|item| match item {
                    DesktopTranscriptItem::AssistantThinking { id, .. } => Some(*id),
                    _ => None,
                });
                (
                    vm.model.streaming.turn_id.or(vm.model.active_turn_id),
                    !vm.model.streaming.thinking.is_empty(),
                    last_thinking_id,
                )
            };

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
                    && self.thinking_durations_ms.peek(&item_id).is_none()
                {
                    self.thinking_durations_ms
                        .insert(item_id, elapsed, std::mem::size_of::<u64>());
                }
                self.preview = None;
                self.live_thinking_expanded = false;
            }

            if session_switched || transcript_changed {
                let vm = self.session.read(cx);
                self.turn_indices = collect_turn_indices(&vm.model.items);
            }

            let next_rows = {
                let vm = self.session.read(cx);
                build_row_fingerprints_with_lookup(
                    &vm.model,
                    |id| self.spill_outputs.peek(id),
                    Some(&self.expanded_diff_ids),
                    self.live_thinking_expanded,
                )
            };

            let action =
                compute_list_sync_action(&self.row_fingerprints, &next_rows, session_switched);
            list_mutated = action != ListSyncAction::Noop;
            self.apply_list_sync_action(action);
            self.row_fingerprints = next_rows;
        }

        // If the view model forced bottom pinning (e.g. submitting a new prompt while scrolled up),
        // snap the list cleanly back to bottom.
        let mut forced_pin = false;
        if next.vm_pinned && !self.pinned_to_bottom {
            self.pinned_to_bottom = true;
            self.scroll_pinned_mirror.set(true);
            self.list_state.scroll_to(ListOffset {
                item_ix: self.row_fingerprints.len(),
                offset_in_item: px(0.0),
            });
            forced_pin = true;
        }

        let theme = self.current_theme(cx);
        self.sync_pulse_entities(&theme, cx);

        session_switched
            || list_mutated
            || forced_pin
            || prev.unread_count != next.unread_count
            || prev.provider_ready != next.provider_ready
            || prev.policy_mode != next.policy_mode
            || busy_changed
            || prev.rewind_points_len != next.rewind_points_len
    }

    fn apply_list_sync_action(&mut self, action: ListSyncAction) {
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
                // GPUI's `ListState::splice` zeroes `offset_in_item` whenever `old_range`
                // contains `logical_scroll_top.item_ix`, which would violently snap a scrolled-up
                // reader back to the top of a tall streaming message or expanded tool card.
                // Preserve the reader's anchor whenever the spliced item is updated in place.
                let preserved_scroll = if !self.pinned_to_bottom && old_range.len() == new_count {
                    let top = self.list_state.logical_scroll_top();
                    (old_range.contains(&top.item_ix) && top.offset_in_item > px(0.0))
                        .then_some(top)
                } else {
                    None
                };
                self.list_state.splice(old_range, new_count);
                if let Some(top) = preserved_scroll {
                    self.list_state.scroll_to(top);
                }
            }
        }
    }

    fn resync_list_only(&mut self, cx: &mut Context<Self>) {
        let next_rows = {
            let vm = self.session.read(cx);
            build_row_fingerprints_with_lookup(
                &vm.model,
                |id| self.spill_outputs.peek(id),
                Some(&self.expanded_diff_ids),
                self.live_thinking_expanded,
            )
        };
        let action = compute_list_sync_action(&self.row_fingerprints, &next_rows, false);
        self.apply_list_sync_action(action);
        self.row_fingerprints = next_rows;
    }

    fn current_theme(&self, cx: &App) -> MedalTheme {
        cx.try_global::<MedalTheme>().copied().unwrap_or_else(|| {
            if self.last_theme_is_dark {
                MedalTheme::dark()
            } else {
                MedalTheme::light()
            }
        })
    }

    fn sync_pulse_entities(&mut self, theme: &MedalTheme, cx: &mut Context<Self>) {
        let (has_streaming_text, streaming_dot_active, jump_dot_active, active_tools) = {
            let model = &self.session.read(cx).model;
            let has_text = !model.streaming.text.is_empty();
            let has_thinking = !model.streaming.thinking.is_empty();
            let has_idle_pulse = model.is_busy
                && !has_text
                && !has_thinking
                && model.streaming.active_tools.is_empty()
                && model.retry_banner.is_none()
                && has_streaming_tail(model);
            let jump_active = !self.pinned_to_bottom && model.is_busy;

            let mut active_tools: Vec<(u64, gpui::Hsla)> = Vec::new();
            let status_pulse_color = |status: ToolStatus| -> Option<gpui::Hsla> {
                match status {
                    ToolStatus::PendingApproval => Some(theme.warning),
                    ToolStatus::Running | ToolStatus::StreamingArgs => Some(theme.accent),
                    ToolStatus::Succeeded | ToolStatus::Failed | ToolStatus::Dropped => None,
                }
            };
            for item in &model.items {
                if let DesktopTranscriptItem::ToolCall(card) = item
                    && let Some(color) = status_pulse_color(card.status)
                {
                    active_tools.push((card.item_id, color));
                }
            }
            for card in &model.streaming.active_tools {
                if let Some(color) = status_pulse_color(card.status) {
                    active_tools.push((card.item_id, color));
                }
            }

            (
                has_text,
                has_thinking || has_idle_pulse,
                jump_active,
                active_tools,
            )
        };

        self.streaming_caret.update(cx, |caret, cx| {
            caret.sync(theme.accent, has_streaming_text, cx);
        });
        self.streaming_dot.update(cx, |dot, cx| {
            dot.sync(theme.accent, streaming_dot_active, cx);
        });
        self.jump_latest_dot
            .update(cx, |dot, cx| dot.sync(theme.accent, jump_dot_active, cx));

        let mut stale_ids: Vec<u64> = self
            .tool_pulse_dots
            .keys()
            .copied()
            .filter(|id| !active_tools.iter().any(|(active_id, _)| active_id == id))
            .collect();
        for stale_id in stale_ids.drain(..) {
            if let Some(dot) = self.tool_pulse_dots.remove(&stale_id) {
                dot.update(cx, |d, cx| d.set_active(false, cx));
            }
        }
        for (item_id, color) in active_tools {
            if let Some(dot) = self.tool_pulse_dots.get(&item_id) {
                dot.update(cx, |d, cx| d.sync(color, true, cx));
            } else {
                let dot = cx.new(|_cx| PulseDot::new(color, px(7.0), true));
                self.tool_pulse_dots.insert(item_id, dot);
            }
        }
    }

    fn expand_tool_diff(&mut self, item_id: u64, cx: &mut Context<Self>) {
        if self.expanded_diff_ids.insert(item_id) {
            self.resync_list_only(cx);
            cx.notify();
        }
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
            self.spill_outputs.peek(&call_id),
            Some(SpillOutputState::Loading)
        ) {
            return;
        }
        let session_gen = self.session_generation;
        self.spill_outputs
            .insert(call_id.clone(), SpillOutputState::Loading, 0);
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
                let bytes = spill_entry_bytes(&result);
                this.spill_outputs.insert(call_id, result, bytes);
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
        &self,
        id: u64,
        text: &str,
        actions: AnyElement,
        attachments: &[crate::state::types::UserAttachmentChip],
        timestamp_ms: i64,
        theme: &MedalTheme,
    ) -> AnyElement {
        let mut thumbs = Vec::with_capacity(attachments.len());
        if !attachments.is_empty() {
            let mut cache = self.image_cache.borrow_mut();
            for (attach_idx, chip) in attachments.iter().enumerate() {
                let cached = if chip.is_image && chip.preview_bytes.is_some() {
                    let key = (id, attach_idx);
                    if let Some(existing) = cache.get(&key) {
                        existing.clone()
                    } else {
                        let built = try_build_thumbnail_image(chip);
                        cache.insert(key, built.clone(), chip.byte_len);
                        built
                    }
                } else {
                    None
                };
                thumbs.push(cached);
            }
        }
        render_user_message(id, text, attachments, &thumbs, actions, timestamp_ms, theme)
    }

    fn user_actions(
        model: &SessionModel,
        id: u64,
        ix: usize,
        text: &str,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let checkpoint = checkpoint_for_row(model, ix);
        let mut actions = div().flex().items_center().gap(px(4.));
        let edit = checkpoint.map_or(text, |p| p.raw_input.as_str()).to_owned();
        if !edit.trim().is_empty() {
            actions = actions.child(
                compact_action_button(("edit-prompt", id), IconName::Pencil, "Edit", theme)
                    .debug_selector(|| format!("chat-edit-{ix}"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ChatViewEvent::Edit(edit.clone()));
                    })),
            );
        }
        if let Some(p) = checkpoint.filter(|p| p.parent_entry_id.is_some() && !model.is_busy) {
            let entry = p.user_entry_id;
            for (key, label, restore) in [
                ("rewind", "Rewind", false),
                ("restore", "Rewind + files…", true),
            ] {
                if restore && model.policy_mode == PolicyMode::Plan {
                    continue;
                }
                actions = actions.child(
                    compact_action_button((key, id), IconName::RotateCcw, label, theme).on_click(
                        cx.listener(move |_, _, _, cx| {
                            cx.emit(ChatViewEvent::Rewind(entry, restore));
                        }),
                    ),
                );
            }
        }
        actions
    }

    fn render_committed_row(
        &self,
        ix: usize,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let vm = self.session.read(cx);
        let Some(item) = vm.model.items.get(ix) else {
            return div().into_any_element();
        };

        match item {
            DesktopTranscriptItem::UserMessage {
                id,
                text,
                attachments,
                timestamp_ms,
                ..
            } => {
                let actions = Self::user_actions(&vm.model, *id, ix, text, theme, cx);
                self.render_user_message_row(
                    *id,
                    text,
                    actions.into_any_element(),
                    attachments,
                    *timestamp_ms,
                    theme,
                )
            }
            DesktopTranscriptItem::AssistantThinking {
                id,
                text,
                redacted,
                collapsed,
                ..
            } => {
                let item_id = *id;
                let duration_ms = self.thinking_durations_ms.peek(&item_id).copied();
                let session = self.session.clone();
                let on_toggle = Box::new(move |_window: &mut Window, cx: &mut gpui::App| {
                    session.update(cx, |vm, cx| {
                        let _ = vm.toggle_thinking_by_id(item_id, cx);
                    });
                });
                render_thinking_card(
                    item_id,
                    text,
                    *redacted,
                    *collapsed,
                    duration_ms,
                    theme,
                    Some(on_toggle),
                    cx,
                )
            }
            DesktopTranscriptItem::AssistantText { id, markdown, .. } => {
                render_assistant_text(*id, markdown, theme, cx)
            }
            DesktopTranscriptItem::ToolCall(card) => {
                self.render_tool_card_row(card, &vm.model, theme, cx)
            }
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
                    *id,
                    *usage,
                    *stop_reason,
                    *duration_ms,
                    *estimated_cost_usd,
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
                render_system_notice(*id, text, *is_error, theme, on_retry)
            }
            DesktopTranscriptItem::CompactionDivider {
                estimated_tokens,
                summary_preview,
                ..
            } => render_compaction_divider(*estimated_tokens, summary_preview.as_deref(), theme),
        }
    }

    fn render_tool_card_row(
        &self,
        card: &ToolCardState,
        model: &SessionModel,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let duration_ms = model.tool_duration_ms(&card.call_id);
        let progress_lines = model.tool_progress_lines(&card.call_id);
        let spill_state = self.spill_outputs.peek(&card.call_id);
        let diff_expanded = self.expanded_diff_ids.contains(&card.item_id);
        let pulse_dot = self.tool_pulse_dots.get(&card.item_id).cloned();

        let cached_args: Option<Arc<str>> = if card.expanded {
            let key: ArgsCacheKey = (
                card.item_id,
                card.input.is_some(),
                card.raw_args.len(),
                card.has_diff(),
            );
            let mut cache = self.args_cache.borrow_mut();
            if let Some(hit) = cache.get(&key) {
                hit.clone()
            } else {
                let formatted = format_tool_args_pretty(card).map(Arc::<str>::from);
                let byte_len = formatted.as_ref().map_or(0, |s| s.len());
                cache.insert(key, formatted.clone(), byte_len);
                formatted
            }
        } else {
            None
        };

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

        let on_expand_diff: Option<DiffExpandHandler> = (!diff_expanded).then(|| {
            let weak = cx.entity().downgrade();
            let item_id = card.item_id;
            Arc::new(move |_window: &mut Window, cx: &mut gpui::App| {
                let _ = weak.update(cx, |this, cx| {
                    this.expand_tool_diff(item_id, cx);
                });
            }) as DiffExpandHandler
        });

        let ctx = ToolCardRenderContext {
            card,
            duration_ms,
            progress_lines,
            spill_state,
            cached_args_json: cached_args.as_deref(),
            pulse_dot,
            diff_expanded,
            theme,
        };
        let el = render_tool_card(
            &ctx,
            ToolCardActions {
                on_toggle: Some(on_toggle),
                on_load_spill,
                on_open_changes,
                on_expand_diff,
            },
            cx,
        );
        reading_column(div().w_full().py(px(4.0)).child(el).into_any_element())
    }

    fn render_streaming_tail_row(&self, theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let vm = self.session.read(cx);
        let model = &vm.model;
        let streaming = &model.streaming;

        let mut col = div().w_full().flex().flex_col();
        let mut rendered_anything = false;

        if let Some(banner) = model.retry_banner.as_deref() {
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
                Some(self.streaming_dot.clone()),
                theme,
                Some(on_toggle),
                cx,
            ));
            rendered_anything = true;
        }

        if !streaming.text.is_empty() {
            let parsed = parse_streaming_markdown_cached(&streaming.text, theme);
            col = col.child(render_streaming_assistant_text(
                &parsed,
                &streaming.text,
                Some(self.streaming_caret.clone()),
                theme,
                cx,
            ));
            rendered_anything = true;
        }

        for card in &streaming.active_tools {
            col = col.child(self.render_tool_card_row(card, model, theme, cx));
            rendered_anything = true;
        }

        if !rendered_anything && model.is_busy {
            let elapsed_ms = streaming
                .started_at_ms
                .and_then(|start| u64::try_from(now_unix_ms().saturating_sub(start)).ok());
            col = col.child(render_streaming_idle_pulse(
                elapsed_ms,
                Some(self.streaming_dot.clone()),
                theme,
            ));
        }

        col.into_any_element()
    }

    fn render_welcome_screen(&self, theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let provider_ready = self.session.read(cx).model.provider_ready;

        let shadow_color = if theme.is_dark {
            hsla(0.0, 0.0, 0.0, 0.35)
        } else {
            hsla(0.0, 0.0, 0.0, 0.08)
        };
        let mark = div()
            .size(px(40.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(12.0))
            .bg(theme.accent_subtle)
            .border_1()
            .border_color(theme.accent_border)
            .shadow(vec![BoxShadow {
                color: shadow_color,
                offset: point(px(0.0), px(2.0)),
                blur_radius: px(8.0),
                spread_radius: px(0.0),
            }])
            .child(icons::icon(IconName::Sparkles, px(20.0), theme.accent));

        let heading = div()
            .text_size(px(20.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_primary)
            .child("What can I help you build?");

        let mut content = div()
            .w_full()
            .max_w(px(580.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(16.0))
            .child(mark)
            .child(heading);

        if !provider_ready {
            content = content.child(Self::render_welcome_setup_strip(theme, cx));
        }

        content = content.child(Self::render_starter_pills(theme, cx));

        // Never place `.justify_center()` directly on an `overflow_y_scroll()` container; use a
        // `min_h_full()` inner flex column with `flex_1()` top/bottom spacers so short viewports
        // scroll cleanly from y=0 without clipping the top heading.
        div()
            .id("chat-welcome-scroll")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .min_h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .px(px(24.0))
                    .py(px(24.0))
                    .child(div().flex_1().min_h(px(16.0)))
                    .child(content)
                    .child(div().flex_1().min_h(px(16.0))),
            )
            .into_any_element()
    }

    fn render_welcome_setup_strip(theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let configure_btn = chrome::button(
            "welcome-configure-provider",
            "Configure",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|_this, _event, _window, cx| {
            cx.emit(ChatViewEvent::OpenModelsSettings);
        }));

        div()
            .id("welcome-provider-setup-strip")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .pl(px(12.0))
            .pr(px(6.0))
            .py(px(5.0))
            .rounded_full()
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(theme.warning.opacity(0.45))
            .child(icons::icon_xs(IconName::AlertTriangle, theme.warning))
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_secondary)
                    .child("Connect a model provider to start"),
            )
            .child(configure_btn)
            .into_any_element()
    }

    fn render_starter_pills(theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let mut row = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(8.0));

        for spec in STARTER_PROMPTS {
            row = row.child(Self::render_starter_pill(spec, theme, cx));
        }

        row.into_any_element()
    }

    fn render_starter_pill(
        spec: StarterPromptSpec,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let hover_bg = theme.bg_surface_hover;
        let hover_border = theme.accent_border;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;
        let prompt = spec.prompt.to_owned();

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "starter-{}",
                spec.label
            ))))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .px(px(13.0))
            .py(px(7.0))
            .rounded_full()
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(theme.border)
            .text_size(MedalTheme::text_xs())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_secondary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| {
                s.bg(hover_bg)
                    .border_color(hover_border)
                    .text_color(text_primary)
            })
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(move |_this, _event, _window, cx| {
                cx.emit(ChatViewEvent::StarterPrompt(prompt.clone()));
            }))
            .child(icons::icon(spec.icon, px(13.0), theme.text_muted))
            .child(spec.label)
            .into_any_element()
    }

    fn render_jump_to_latest_pill(
        &self,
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
            .gap(px(6.0))
            .px(px(13.0))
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
            pill = pill.child(self.jump_latest_dot.clone());
        }

        pill = pill
            .child(icons::icon_xs(IconName::ArrowDown, theme.text_primary))
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_primary)
                    .whitespace_nowrap()
                    .child("Jump to latest"),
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
            .right(px(28.0))
            .child(pill)
            .into_any_element()
    }

    fn scroll_thumb(&self, theme: &MedalTheme) -> impl IntoElement {
        let list = self.list_state.clone();
        let color = theme.border;

        gpui::canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let max = list.max_offset_for_scrollbar().height;
                let position = if max > px(0.) {
                    (-list.scroll_px_offset_for_scrollbar().y / max).clamp(0., 1.)
                } else {
                    0.5
                };
                let height = bounds.size.height;
                let thumb = (height * (height / (height + max).max(px(1.))))
                    .clamp(px(24.), px(60.))
                    .min(height);
                let origin = bounds.origin + point(px(0.), (height - thumb) * position);
                window.paint_quad(
                    gpui::fill(gpui::Bounds::new(origin, gpui::size(px(3.), thumb)), color)
                        .corner_radii(px(2.)),
                );
            },
        )
        .w(px(3.))
        .h_full()
    }

    fn turn_rail(&self, theme: &MedalTheme, window: &Window, cx: &Context<Self>) -> AnyElement {
        if self.turn_indices.is_empty() {
            return div().into_any_element();
        }
        let top = self.list_state.logical_scroll_top().item_ix;
        let active = self
            .turn_indices
            .partition_point(|ix| *ix <= top)
            .saturating_sub(1);
        let active_ix = self.turn_indices[active];
        let mut rail = div()
            .id("turn-rail")
            .absolute()
            .right_0()
            .top_0()
            .bottom_0()
            .w(px(22.))
            .py(px(8.))
            .flex()
            .flex_col()
            .justify_center()
            .items_end()
            .debug_selector(|| "turn-rail".into())
            .on_hover(cx.listener(move |this, open: &bool, _, cx| {
                this.preview = open.then_some(active_ix);
                cx.notify();
            }));
        if self.preview.is_none() {
            return rail
                .pr(px(5.))
                .child(self.scroll_thumb(theme))
                .into_any_element();
        }
        let last_turn_ix = self.turn_indices.last().copied();
        let mut ticks = div()
            .id("turn-ticks")
            .w_full()
            .max_h(gpui::relative(0.8))
            .overflow_y_scroll()
            .flex()
            .flex_col();
        for &ix in &self.turn_indices {
            let selected = self.preview == Some(ix);
            let is_bottom_turn = last_turn_ix == Some(ix);
            ticks = ticks.child(
                div()
                    .id(("turn", ix))
                    .h(px(14.))
                    .flex_shrink_0()
                    .w_full()
                    .pr(px(5.))
                    .flex()
                    .items_center()
                    .justify_end()
                    .cursor_pointer()
                    .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                        if *over {
                            this.preview = Some(ix);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_bottom_turn {
                            this.jump_to_latest(cx);
                            return;
                        }
                        this.list_state.scroll_to(ListOffset {
                            item_ix: ix,
                            offset_in_item: px(0.),
                        });
                        if this.list_state.max_offset_for_scrollbar().height > px(0.) {
                            this.scroll_pinned_mirror.set(false);
                            this.handle_scroll_pin_change(false, cx);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .rounded_full()
                            .h(px(2.))
                            .w(px(if selected { 16. } else { 10. }))
                            .bg(if selected {
                                theme.text_primary
                            } else {
                                theme.text_muted
                            }),
                    ),
            );
        }
        rail = rail.child(ticks);
        if let Some(ix) = self.preview {
            let items = &self.session.read(cx).model.items;
            if let Some(DesktopTranscriptItem::UserMessage { text, .. }) = items.get(ix) {
                rail = rail.child(Self::turn_preview(items, ix, text, theme, window));
            }
        }
        rail.into_any_element()
    }

    fn turn_preview(
        items: &[DesktopTranscriptItem],
        ix: usize,
        text: &str,
        theme: &MedalTheme,
        window: &Window,
    ) -> impl IntoElement {
        let reply = items[ix + 1..]
            .iter()
            .take_while(|i| !matches!(i, DesktopTranscriptItem::UserMessage { .. }))
            .find_map(|item| match item {
                DesktopTranscriptItem::AssistantText { markdown, .. } => Some(markdown),
                _ => None,
            });
        let preview = |s: &str| {
            s.chars()
                .take(220)
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        gpui::anchored()
            .anchor(gpui::Corner::TopRight)
            .position(window.mouse_position() + point(px(-24.), px(-40.)))
            .snap_to_window_with_margin(px(8.))
            .child(
                chrome::card_shell(theme)
                    .debug_selector(|| "turn-preview".into())
                    .w(px(328.))
                    .p(px(12.))
                    .gap(px(6.))
                    .text_size(MedalTheme::text_sm())
                    .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(
                        if text.is_empty() {
                            "Attachment".to_owned()
                        } else {
                            preview(text)
                        },
                    ))
                    .children(reply.map(|r| {
                        div()
                            .text_color(theme.text_secondary)
                            .line_clamp(3)
                            .child(preview(r))
                    })),
            )
    }

    fn resolve_theme(&mut self, window: &Window, cx: &mut Context<Self>) -> MedalTheme {
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(|| MedalTheme::for_appearance(window.appearance()));
        if theme.is_dark != self.last_theme_is_dark {
            self.last_theme_is_dark = theme.is_dark;
            self.sync_pulse_entities(&theme, cx);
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

        stage = stage
            .child(transcript_list)
            .child(self.turn_rail(&theme, window, cx));

        if !self.pinned_to_bottom {
            stage = stage.child(self.render_jump_to_latest_pill(unread_count, is_busy, &theme, cx));
        }

        stage
    }
}

fn compact_action_button(
    id: impl Into<ElementId>,
    icon_name: IconName,
    label: impl Into<SharedString>,
    theme: &MedalTheme,
) -> Stateful<gpui::Div> {
    let hover_bg = theme.bg_surface_hover;
    let active_bg = theme.bg_surface_active;
    let hover_text = theme.text_primary;
    let focus_border = theme.border_focus;

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .h(px(24.0))
        .px(px(8.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_canvas.opacity(0.0))
        .border_1()
        .border_color(theme.bg_canvas.opacity(0.0))
        .text_color(theme.text_secondary)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::NORMAL)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icons::icon_xs(icon_name, theme.text_muted))
        .child(label.into())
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
    use crate::ui::primitives::MarkdownCacheKey;

    #[test]
    fn checkpoint_resolution_respects_entry_ids_and_live_prompt_order() {
        let mut model = SessionModel::new(PathBuf::from("/tmp"));
        let entry = medal_protocol::EntryId::new();
        model.rewind_points.push(medal_core::RewindPoint {
            turn_index: 1,
            user_entry_id: entry,
            parent_entry_id: None,
            preview: "a".into(),
            raw_input: "a".into(),
            timestamp_ms: 0,
        });
        model.push_user_message("a".into(), Vec::new(), 0);
        model.push_user_message("a".into(), Vec::new(), 1);
        assert_eq!(checkpoint_for_row(&model, 0).unwrap().user_entry_id, entry);
        assert!(checkpoint_for_row(&model, 1).is_none());
        if let DesktopTranscriptItem::UserMessage { entry_id, .. } = &mut model.items[0] {
            *entry_id = Some(medal_protocol::EntryId::new());
        }
        assert!(checkpoint_for_row(&model, 0).is_none());
    }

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

    #[test]
    fn bounded_lru_enforces_entry_and_byte_caps() {
        let mut entry_capped = BoundedLru::<usize, usize>::new(3, None);
        entry_capped.insert(1, 10, 0);
        entry_capped.insert(2, 20, 0);
        entry_capped.insert(3, 30, 0);
        // Touch key 1 so key 2 becomes least-recently-used.
        assert_eq!(entry_capped.get(&1), Some(&10));
        entry_capped.insert(4, 40, 0);
        assert_eq!(entry_capped.len(), 3);
        assert!(entry_capped.peek(&2).is_none());
        assert_eq!(entry_capped.peek(&1), Some(&10));
        assert_eq!(entry_capped.peek(&3), Some(&30));
        assert_eq!(entry_capped.peek(&4), Some(&40));

        // Byte-budget LRU (like spill_outputs 2 MiB budget).
        let mut byte_capped = BoundedLru::<usize, String>::new(8, Some(100));
        byte_capped.insert(1, "a".repeat(45), 45);
        byte_capped.insert(2, "b".repeat(45), 45);
        assert_eq!(byte_capped.total_bytes(), 90);
        // Inserting 40 more bytes exceeds 100 -> evicts oldest entry (1).
        byte_capped.insert(3, "c".repeat(40), 40);
        assert!(byte_capped.peek(&1).is_none());
        assert_eq!(byte_capped.len(), 2);
        assert_eq!(byte_capped.total_bytes(), 85);
    }

    #[test]
    fn committed_row_fingerprint_tracks_stop_reason_and_tool_progress_lines() {
        let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/medal-ws"));
        let spills = HashMap::new();
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("c_prog").expect("call id");

        let _ = vm.submit_user_prompt_pure("Build".to_owned(), &[], 1_000);
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
            1_010,
        );
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "shell_exec".to_owned(),
                input: Some(json!({"command": "cargo check"})),
            }),
            1_020,
        );
        let before_prog = build_row_fingerprints(&vm.model, &spills, false);

        // Appending a ToolProgress line must change the ToolCall row fingerprint.
        let _ = vm.apply_event_at_pure(
            BridgeEvent::Agent(AgentEvent::ToolProgress {
                turn_id,
                call_id: call_id.clone(),
                message: "Compiling medal-desktop".to_owned(),
            }),
            1_030,
        );
        let after_prog = build_row_fingerprints(&vm.model, &spills, false);
        assert_ne!(before_prog, after_prog);

        // Distinct TurnFooter stop_reasons produce distinct fingerprints.
        let footer_ok = DesktopTranscriptItem::TurnFooter {
            id: 99,
            turn_id,
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
            duration_ms: Some(120),
            estimated_cost_usd: None,
        };
        let footer_failed = DesktopTranscriptItem::TurnFooter {
            id: 99,
            turn_id,
            usage: TokenUsage::default(),
            stop_reason: StopReason::Failed,
            duration_ms: Some(120),
            estimated_cost_usd: None,
        };
        let fp_ok = fingerprint_committed_item(&footer_ok, &vm.model, &|_| None, None);
        let fp_failed = fingerprint_committed_item(&footer_failed, &vm.model, &|_| None, None);
        assert_ne!(fp_ok, fp_failed);
    }

    #[gpui::test]
    fn chat_view_skips_notifications_for_unrelated_session_updates(cx: &mut gpui::TestAppContext) {
        let notify_count = Rc::new(Cell::new(0usize));
        let notify_count_clone = notify_count.clone();
        let session_slot: Rc<RefCell<Option<Entity<SessionViewModel>>>> =
            Rc::new(RefCell::new(None));
        let session_slot_clone = session_slot.clone();

        let (chat, vcx) = cx.add_window_view(|window, cx| {
            let session = cx.new(|_cx| SessionViewModel::new(TabId::new(), PathBuf::from("/tmp")));
            *session_slot_clone.borrow_mut() = Some(session.clone());
            let view = ChatView::new(session, window, cx);
            let entity = cx.entity();
            cx.observe(&entity, move |_this, _chat, _cx| {
                notify_count_clone.set(notify_count_clone.get() + 1);
            })
            .detach();
            view
        });
        vcx.run_until_parked();
        notify_count.set(0);

        let session = session_slot.borrow().clone().expect("session");
        // Mutating an unrelated domain (selected change / inspector tab / composer prefill) must
        // NOT notify ChatView or rebuild list rows.
        session.update(vcx, |vm, cx| {
            vm.set_selected_change(Some(0), cx);
            vm.set_composer_prefill(Some("draft".to_owned()), cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            notify_count.get(),
            0,
            "ChatView must ignore unrelated changes/composer notifications"
        );
        chat.read_with(vcx, |view, _cx| assert_eq!(view.row_count(), 0));
    }
}
