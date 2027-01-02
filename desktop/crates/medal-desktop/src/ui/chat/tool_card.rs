//! Progressive-disclosure tool execution cards for the Medal Desktop chat transcript.
//!
//! Renders both live streaming/running tool invocations and completed historical tool calls with
//! semantic status dots, concise targets, colored `+N -M` diff stats, bounded live progress tails,
//! unified diff views, 1-click output copy, and lazy spill-file loading.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use gpui::{
    AnyElement, App, Div, ElementId, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, StyledText,
    TextRun, Window, div, font, px, relative,
};
use medal_protocol::{collapse_whitespace_preview, floor_char_boundary};

use crate::state::transcript::format_tool_target;
use crate::state::types::{ToolCardState, ToolStatus};
use crate::theme::MedalTheme;
use crate::ui::primitives::diff_view::{
    DiffExpandHandler, looks_like_unified_diff, render_unified_diff_with_limit,
};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::markdown::SelectableText;
use crate::ui::primitives::pulse::PulseDot;
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, chrome};

/// Maximum number of raw text output lines rendered inline inside an expanded tool card.
pub const MAX_INLINE_OUTPUT_LINES: usize = 200;

/// Maximum UTF-8 byte length rendered inline inside an expanded tool card before capping.
pub const MAX_INLINE_OUTPUT_BYTES: usize = 64 * 1024;

/// Maximum bytes read from a disk spill file when the user clicks `Load full output`.
pub const MAX_SPILL_PREVIEW_BYTES: usize = 256 * 1024;

/// Maximum unified diff lines rendered inline inside an expanded tool card.
pub const MAX_DIFF_PREVIEW_LINES: usize = 240;

/// Maximum live `ToolProgress` tail lines displayed directly beneath a collapsed running header.
pub const MAX_VISIBLE_PROGRESS_LINES: usize = 6;

/// Maximum characters displayed in a single-line collapsed error preview snippet.
const MAX_ERROR_PREVIEW_CHARS: usize = 140;

/// Maximum UTF-8 bytes displayed for a compact structured arguments preview inside an expanded card.
const MAX_ARGS_PREVIEW_BYTES: usize = 1024;

/// Click handler signature used by interactive controls inside [`render_tool_card`].
pub type ToolCardCallback = Box<dyn Fn(&mut Window, &mut App) + 'static>;

/// Lazy-loaded spill file preview state for a truncated tool output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpillOutputState {
    /// Background disk read is currently in progress.
    Loading,
    /// Bounded preview text read from disk alongside total size and truncation indicator.
    Loaded {
        /// UTF-8 (lossy) preview text loaded from the spill file.
        content: String,
        /// Total file size in bytes on disk (or bytes observed when metadata unavailable).
        total_bytes: u64,
        /// Whether the file exceeded [`MAX_SPILL_PREVIEW_BYTES`] and was capped.
        capped: bool,
    },
    /// Safe human-readable error if the spill file is missing or unreadable.
    Error(String),
}

/// Interactive callbacks wired from [`crate::ui::chat::ChatView`] into [`render_tool_card`].
#[derive(Default)]
pub struct ToolCardActions {
    /// Invoked when the user clicks the tool card header to toggle expansion.
    pub on_toggle: Option<ToolCardCallback>,
    /// Invoked when the user clicks `Load full output` (or `Retry`) for a spilled output file.
    pub on_load_spill: Option<ToolCardCallback>,
    /// Invoked when the user clicks the `+N -M` diff stats pill or `Open Changes` button.
    pub on_open_changes: Option<ToolCardCallback>,
    /// Invoked when the user clicks `Show all N lines` on a truncated unified diff.
    pub on_expand_diff: Option<DiffExpandHandler>,
}

impl fmt::Debug for ToolCardActions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCardActions")
            .field("has_toggle", &self.on_toggle.is_some())
            .field("has_load_spill", &self.on_load_spill.is_some())
            .field("has_open_changes", &self.on_open_changes.is_some())
            .field("has_expand_diff", &self.on_expand_diff.is_some())
            .finish()
    }
}

/// Borrowed data inputs required to render a single [`ToolCardState`].
#[derive(Debug)]
pub struct ToolCardRenderContext<'a> {
    /// Tool card state (committed or streaming).
    pub card: &'a ToolCardState,
    /// Optional wall-clock execution duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Optional live `ToolProgress` ring buffer from `SessionModel`.
    pub progress_lines: Option<&'a VecDeque<String>>,
    /// Optional lazy-loaded spill file preview state.
    pub spill_state: Option<&'a SpillOutputState>,
    /// Optional cached pretty-printed arguments string (avoids per-frame JSON serialization).
    pub cached_args_json: Option<&'a str>,
    /// Isolated [`PulseDot`] entity used for active/pending status without notifying `ChatView`.
    pub pulse_dot: Option<Entity<PulseDot>>,
    /// Whether an inline unified diff preview has been expanded past [`MAX_DIFF_PREVIEW_LINES`].
    pub diff_expanded: bool,
    /// Active Medal theme palette.
    pub theme: &'a MedalTheme,
}

/// Return the semantic Lucide [`IconName`] matched to a Medal tool name.
pub fn tool_icon(tool_name: &str) -> IconName {
    match tool_name {
        "read_file" => IconName::FileText,
        "edit_file" | "multi_edit" | "write_file" => IconName::Pencil,
        "shell_exec" | "shell_bg_start" | "shell_bg_poll" | "shell_bg_stop" => IconName::Terminal,
        "glob" | "list_dir" => IconName::Folder,
        "grep" => IconName::Search,
        "todo_write" => IconName::ListChecks,
        "ask_user" => IconName::HelpCircle,
        "spawn_subagent" => IconName::Cpu,
        "web_fetch" | "web_search" => IconName::Globe,
        _ => IconName::Wrench,
    }
}

/// Format structured or raw tool arguments into a display-ready string for caching.
///
/// Returns `None` when the tool has no meaningful arguments (empty JSON object or blank string)
/// or when completed diff cards omit redundant argument echoes.
pub fn format_tool_args_pretty(card: &ToolCardState) -> Option<String> {
    if card.has_diff() && matches!(card.status, ToolStatus::Succeeded | ToolStatus::Failed) {
        return None;
    }
    if let Some(val) = &card.input {
        if val.as_object().is_some_and(serde_json::Map::is_empty) {
            return None;
        }
        serde_json::to_string_pretty(val).ok()
    } else if !card.raw_args.trim().is_empty() {
        Some(card.raw_args.clone())
    } else {
        None
    }
}

/// Format a millisecond duration concisely (`42ms`, `1.4s`, `2m 5s`).
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    if ms < 60_000 {
        let tenths = ms / 100;
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    let total_secs = ms / 1_000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}m {secs}s")
}

/// Format a byte length into a concise human-readable unit (`512 B`, `14.2 KB`, `3.4 MB`).
pub fn format_bytes_u64(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        return format!("{bytes} B");
    }
    if bytes < MIB {
        let tenths = bytes.saturating_mul(10) / KIB;
        return format!("{}.{} KB", tenths / 10, tenths % 10);
    }
    let tenths = bytes.saturating_mul(10) / MIB;
    format!("{}.{} MB", tenths / 10, tenths % 10)
}

/// Safely read a bounded UTF-8 preview from a tool output spill file on disk.
///
/// Caps reads at [`MAX_SPILL_PREVIEW_BYTES`] to protect memory and UI responsiveness, and returns
/// [`SpillOutputState::Error`] cleanly if the file has been deleted or cannot be opened.
pub fn read_spill_preview(path: &str) -> SpillOutputState {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return SpillOutputState::Error("Spill path is empty".to_owned());
    }

    let file = match File::open(trimmed) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return SpillOutputState::Error(
                "Full output spill file is no longer available on disk".to_owned(),
            );
        }
        Err(err) => {
            return SpillOutputState::Error(format!("Unable to open spill file: {err}"));
        }
    };

    let metadata_bytes = file.metadata().ok().map(|meta| meta.len());
    let limit_u64 = u64::try_from(MAX_SPILL_PREVIEW_BYTES).unwrap_or(256 * 1024);
    let mut reader = file.take(limit_u64.saturating_add(1));
    let mut buf = Vec::new();
    if let Err(err) = reader.read_to_end(&mut buf) {
        return SpillOutputState::Error(format!("Failed reading spill file: {err}"));
    }

    let capped = buf.len() > MAX_SPILL_PREVIEW_BYTES;
    if capped {
        buf.truncate(MAX_SPILL_PREVIEW_BYTES);
    }
    let total_bytes = metadata_bytes.unwrap_or_else(|| u64::try_from(buf.len()).unwrap_or(0));
    let content = String::from_utf8_lossy(&buf).into_owned();

    SpillOutputState::Loaded {
        content,
        total_bytes,
        capped,
    }
}

/// Bound raw textual output by `max_lines` and `max_bytes`, returning `(display_text, omitted_lines)`.
pub fn truncate_output_for_display(
    text: &str,
    max_lines: usize,
    max_bytes: usize,
) -> (String, usize) {
    if text.is_empty() {
        return (String::new(), 0);
    }

    let total_lines = text.lines().count();
    let mut out = String::new();
    let mut kept_lines = 0usize;

    for (idx, raw_line) in text.lines().enumerate() {
        if idx >= max_lines {
            break;
        }
        let clean = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let sep_len = usize::from(idx > 0);
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining <= sep_len {
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        let line_budget = remaining.saturating_sub(sep_len);
        if clean.len() <= line_budget {
            out.push_str(clean);
        } else {
            let cut = floor_char_boundary(clean, line_budget);
            out.push_str(&clean[..cut]);
            out.push('…');
            kept_lines = kept_lines.saturating_add(1);
            break;
        }
        kept_lines = kept_lines.saturating_add(1);
    }

    (out, total_lines.saturating_sub(kept_lines))
}

/// Render a progressive-disclosure tool execution card for `ctx.card`.
pub fn render_tool_card(
    ctx: &ToolCardRenderContext<'_>,
    mut actions: ToolCardActions,
    cx: &App,
) -> AnyElement {
    let card = ctx.card;
    let theme = ctx.theme;
    let header_id = ElementId::from(("tool-card-hdr", card.item_id));

    let is_quiet_collapsed =
        !card.expanded && matches!(card.status, ToolStatus::Succeeded | ToolStatus::Dropped);

    let bg_color = if is_quiet_collapsed {
        theme.bg_sidebar.opacity(0.65)
    } else {
        theme.bg_elevated
    };

    let border_color = match card.status {
        ToolStatus::Failed => theme.danger.opacity(0.45),
        ToolStatus::PendingApproval => theme.warning.opacity(0.55),
        ToolStatus::Running | ToolStatus::StreamingArgs => theme.accent_border,
        ToolStatus::Succeeded | ToolStatus::Dropped if card.expanded => theme.border,
        ToolStatus::Succeeded | ToolStatus::Dropped => theme.border_subtle,
    };

    let mut container = div()
        .id(("tool-card", card.item_id))
        .w_full()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .bg(bg_color)
        .border_1()
        .border_color(border_color)
        .overflow_hidden()
        .child(render_header(
            header_id,
            card,
            ctx.duration_ms,
            ctx.pulse_dot.as_ref(),
            theme,
            actions.on_toggle.take(),
            actions.on_open_changes.take(),
        ));

    if card.expanded {
        container = container.child(render_expanded_body(
            ctx,
            actions.on_load_spill.take(),
            actions.on_expand_diff.take(),
            cx,
        ));
    } else if card.status == ToolStatus::Running {
        let tail = collect_progress_tail(card, ctx.progress_lines, MAX_VISIBLE_PROGRESS_LINES);
        if !tail.is_empty() {
            container = container.child(render_progress_tail(&tail, theme));
        }
    } else if card.status == ToolStatus::StreamingArgs
        && card.summary_target.is_none()
        && !card.raw_args.trim().is_empty()
    {
        let preview = collapse_whitespace_preview(&card.raw_args, 96);
        if !preview.is_empty() {
            container = container.child(render_inline_caption(&preview, false, theme));
        }
    } else if card.is_error
        && let Some(preview) = card.output_preview.as_deref()
    {
        let compact = collapse_whitespace_preview(preview, MAX_ERROR_PREVIEW_CHARS);
        if !compact.is_empty() {
            container = container.child(render_inline_caption(&compact, true, theme));
        }
    }

    container.into_any_element()
}

fn render_header(
    id: ElementId,
    card: &ToolCardState,
    duration_ms: Option<u64>,
    pulse_dot: Option<&Entity<PulseDot>>,
    theme: &MedalTheme,
    on_toggle: Option<ToolCardCallback>,
    on_open_changes: Option<ToolCardCallback>,
) -> AnyElement {
    let hover_bg = theme.bg_surface_hover;
    let active_bg = theme.bg_surface_active;

    let mut row = div()
        .id(id)
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(MedalTheme::space_3())
        .py(px(7.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(active_bg))
        .child(render_header_left(card, pulse_dot, theme))
        .child(render_header_right(
            card,
            duration_ms,
            theme,
            on_open_changes,
        ));

    if let Some(toggle_cb) = on_toggle {
        row = row.on_click(move |_event, window, cx| {
            toggle_cb(window, cx);
        });
    }

    row.into_any_element()
}

fn render_header_left(
    card: &ToolCardState,
    pulse_dot: Option<&Entity<PulseDot>>,
    theme: &MedalTheme,
) -> Div {
    let display_name = if card.tool_name.trim().is_empty() {
        "tool"
    } else {
        card.tool_name.as_str()
    };
    let target = card
        .summary_target
        .clone()
        .or_else(|| format_tool_target(display_name, card.input.as_ref()))
        .or_else(|| (card.status == ToolStatus::StreamingArgs).then(|| "preparing…".to_owned()));

    let icon_color = match card.status {
        ToolStatus::Running | ToolStatus::StreamingArgs => theme.accent,
        ToolStatus::PendingApproval => theme.warning,
        ToolStatus::Failed => theme.danger,
        ToolStatus::Succeeded | ToolStatus::Dropped => theme.text_muted,
    };

    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(render_status_indicator(card.status, pulse_dot, theme))
        .child(icons::icon_sm(tool_icon(display_name), icon_color))
        .child(
            div()
                .flex_shrink_0()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .whitespace_nowrap()
                .child(SharedString::from(display_name.to_owned())),
        );

    if let Some(target_text) = target {
        left = left.child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_secondary)
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(target_text)),
        );
    }

    left
}

fn render_header_right(
    card: &ToolCardState,
    duration_ms: Option<u64>,
    theme: &MedalTheme,
    on_open_changes: Option<ToolCardCallback>,
) -> Div {
    let mut right = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0));

    match card.status {
        ToolStatus::PendingApproval => {
            right = right.child(chrome::badge("Approval", BadgeTone::Warning, theme));
        }
        ToolStatus::StreamingArgs => {
            right = right.child(chrome::badge("Streaming", BadgeTone::Accent, theme));
        }
        ToolStatus::Failed => {
            right = right.child(chrome::badge("Error", BadgeTone::Danger, theme));
        }
        ToolStatus::Dropped => {
            right = right.child(chrome::badge("Dropped", BadgeTone::Neutral, theme));
        }
        ToolStatus::Running | ToolStatus::Succeeded => {}
    }

    if card.added_lines > 0 || card.removed_lines > 0 {
        right = right.child(render_diff_stats_pill(
            card.item_id,
            card.added_lines,
            card.removed_lines,
            theme,
            on_open_changes,
        ));
    }

    if let Some(ms) = duration_ms {
        right = right.child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .whitespace_nowrap()
                .child(SharedString::from(format_duration_ms(ms))),
        );
    }

    let chevron_icon = if card.expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    right.child(icons::icon_xs(chevron_icon, theme.text_muted))
}

fn render_status_indicator(
    status: ToolStatus,
    pulse_dot: Option<&Entity<PulseDot>>,
    theme: &MedalTheme,
) -> AnyElement {
    match status {
        ToolStatus::Running | ToolStatus::StreamingArgs => {
            if let Some(dot) = pulse_dot {
                dot.clone().into_any_element()
            } else {
                chrome::status_dot(BadgeTone::Accent, theme).into_any_element()
            }
        }
        ToolStatus::PendingApproval => {
            if let Some(dot) = pulse_dot {
                dot.clone().into_any_element()
            } else {
                chrome::status_dot(BadgeTone::Warning, theme).into_any_element()
            }
        }
        ToolStatus::Succeeded => {
            icons::icon_xs(IconName::CheckCircle, theme.success).into_any_element()
        }
        ToolStatus::Failed => icons::icon_xs(IconName::XCircle, theme.danger).into_any_element(),
        ToolStatus::Dropped => icons::icon_xs(IconName::Ban, theme.text_muted).into_any_element(),
    }
}

fn render_diff_stats_pill(
    item_id: u64,
    added: usize,
    removed: usize,
    theme: &MedalTheme,
    on_open_changes: Option<ToolCardCallback>,
) -> AnyElement {
    let mut inner = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap();

    if added > 0 {
        inner = inner.child(
            div()
                .text_color(theme.diff_add_fg)
                .child(SharedString::from(format!("+{added}"))),
        );
    }
    if removed > 0 {
        inner = inner.child(
            div()
                .text_color(theme.diff_del_fg)
                .child(SharedString::from(format!("-{removed}"))),
        );
    }

    let hover_bg = theme.bg_surface_active;
    let hover_border = theme.border_strong;
    let mut pill = div()
        .id(("tool-diff-stats", item_id))
        .flex()
        .flex_shrink_0()
        .items_center()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border_subtle)
        .child(inner);

    if let Some(open_cb) = on_open_changes {
        pill = pill
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).border_color(hover_border))
            .on_click(move |_event, window, cx| {
                cx.stop_propagation();
                open_cb(window, cx);
            });
    }

    pill.into_any_element()
}

fn collect_progress_tail(
    card: &ToolCardState,
    progress_lines: Option<&VecDeque<String>>,
    max_lines: usize,
) -> Vec<String> {
    if let Some(lines) = progress_lines
        && !lines.is_empty()
    {
        let skip = lines.len().saturating_sub(max_lines);
        return lines.iter().skip(skip).cloned().collect();
    }
    if let Some(msg) = card.progress_message.as_deref() {
        let all: Vec<&str> = msg
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .collect();
        let skip = all.len().saturating_sub(max_lines);
        return all.into_iter().skip(skip).map(str::to_owned).collect();
    }
    Vec::new()
}

fn render_progress_tail(lines: &[String], theme: &MedalTheme) -> Div {
    let mono_font = font(MedalTheme::mono_font());
    let mut col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .px(MedalTheme::space_3())
        .py(px(7.0))
        .bg(theme.bg_code)
        .border_t_1()
        .border_color(theme.border_subtle)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs())
        .line_height(relative(1.4))
        .text_color(theme.text_muted);

    for line in lines {
        let display = if line.contains('\t') {
            line.replace('\t', "    ")
        } else {
            line.clone()
        };
        let run = TextRun {
            len: display.len(),
            font: mono_font.clone(),
            color: theme.text_muted,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        col = col.child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(StyledText::new(SharedString::from(display)).with_runs(vec![run])),
        );
    }

    col
}

fn render_inline_caption(text: &str, is_error: bool, theme: &MedalTheme) -> Div {
    let bg = if is_error {
        theme.danger_subtle
    } else {
        theme.bg_code
    };
    let fg = if is_error {
        theme.danger
    } else {
        theme.text_muted
    };
    div()
        .w_full()
        .px(MedalTheme::space_3())
        .py(px(5.0))
        .bg(bg)
        .border_t_1()
        .border_color(theme.border_subtle)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs())
        .text_color(fg)
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(SharedString::from(text.to_owned()))
}

fn render_expanded_body(
    ctx: &ToolCardRenderContext<'_>,
    on_load_spill: Option<ToolCardCallback>,
    on_expand_diff: Option<DiffExpandHandler>,
    cx: &App,
) -> Div {
    let card = ctx.card;
    let theme = ctx.theme;

    let mut body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_3())
        .py(px(10.0))
        .bg(theme.bg_canvas)
        .border_t_1()
        .border_color(theme.border_subtle);

    if let Some(args_el) = render_args_section(card, ctx.cached_args_json, theme, cx) {
        body = body.child(args_el);
    }

    let mut has_progress = false;
    if card.status == ToolStatus::Running {
        let progress = collect_progress_tail(card, ctx.progress_lines, 20);
        if !progress.is_empty() {
            has_progress = true;
            body = body.child(render_expanded_progress_box(card.item_id, &progress, theme));
        }
    }

    let loaded_spill_text = match ctx.spill_state {
        Some(SpillOutputState::Loaded { content, .. }) => Some(content.as_str()),
        _ => None,
    };
    let primary_output = loaded_spill_text.or_else(|| card.effective_output());

    let diff_payload =
        if let Some(loaded) = loaded_spill_text.filter(|s| looks_like_unified_diff(s)) {
            Some(loaded)
        } else if let Some(diff) = card.diff_text.as_deref().filter(|d| !d.is_empty()) {
            Some(diff)
        } else {
            primary_output.filter(|out| looks_like_unified_diff(out))
        };

    if let Some(diff_src) = diff_payload {
        body = body.child(render_diff_section(
            card,
            diff_src,
            ctx.diff_expanded,
            on_expand_diff,
            theme,
            cx,
        ));
    } else if let Some(out_text) = primary_output.filter(|s| !s.trim().is_empty()) {
        body = body.child(render_output_section(
            card,
            out_text,
            loaded_spill_text.is_some(),
            theme,
            cx,
        ));
    } else if let Some(empty_caption) = match card.status {
        ToolStatus::Succeeded => Some("(no output)"),
        ToolStatus::Running if !has_progress => Some("Running…"),
        ToolStatus::PendingApproval => Some("Awaiting approval…"),
        ToolStatus::StreamingArgs if card.raw_args.trim().is_empty() => {
            Some("Streaming tool arguments…")
        }
        ToolStatus::Dropped => Some("Tool call dropped before execution"),
        _ => None,
    } {
        body = body.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(empty_caption),
        );
    }

    if let Some(spill_path) = card.spill_path.as_deref() {
        body = body.child(render_spill_banner(
            card,
            spill_path,
            ctx.spill_state,
            theme,
            on_load_spill,
        ));
    }

    body
}

fn render_args_section(
    card: &ToolCardState,
    cached_args_json: Option<&str>,
    theme: &MedalTheme,
    cx: &App,
) -> Option<AnyElement> {
    let owned_fallback;
    let raw = if let Some(cached) = cached_args_json {
        cached
    } else {
        owned_fallback = format_tool_args_pretty(card)?;
        owned_fallback.as_str()
    };

    let (bounded, omitted) = truncate_output_for_display(raw, 14, MAX_ARGS_PREVIEW_BYTES);
    let label = if omitted > 0 {
        format!("Arguments (+{omitted} lines)")
    } else {
        "Arguments".to_owned()
    };

    Some(
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(SharedString::from(label)),
                    )
                    .child(chrome::copy_button_with_feedback(
                        ("tool-copy-args", card.item_id),
                        "Copy",
                        raw.to_owned(),
                        theme,
                        cx,
                    )),
            )
            .child(render_mono_code_box(
                ("tool-args-box", card.item_id),
                &bounded,
                false,
                theme,
            ))
            .into_any_element(),
    )
}

fn render_expanded_progress_box(item_id: u64, lines: &[String], theme: &MedalTheme) -> AnyElement {
    let joined = lines.join("\n");
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .child("Live progress"),
        )
        .child(render_mono_code_box(
            ("tool-progress-expanded", item_id),
            &joined,
            false,
            theme,
        ))
        .into_any_element()
}

fn render_diff_section(
    card: &ToolCardState,
    diff_src: &str,
    diff_expanded: bool,
    on_expand_diff: Option<DiffExpandHandler>,
    theme: &MedalTheme,
    cx: &App,
) -> AnyElement {
    let max_lines = (!diff_expanded).then_some(MAX_DIFF_PREVIEW_LINES);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(icons::icon_xs(IconName::FileDiff, theme.text_secondary))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child("Diff"),
                        ),
                )
                .child(chrome::copy_button_with_feedback(
                    ("tool-copy-diff", card.item_id),
                    "Copy",
                    diff_src.to_owned(),
                    theme,
                    cx,
                )),
        )
        .child(render_unified_diff_with_limit(
            ("tool-diff-view", card.item_id),
            diff_src,
            max_lines,
            theme,
            on_expand_diff,
        ))
        .into_any_element()
}

fn render_output_section(
    card: &ToolCardState,
    output: &str,
    full_spill_loaded: bool,
    theme: &MedalTheme,
    cx: &App,
) -> AnyElement {
    let (max_lines, max_bytes) = if full_spill_loaded {
        (2_000, MAX_SPILL_PREVIEW_BYTES)
    } else {
        (MAX_INLINE_OUTPUT_LINES, MAX_INLINE_OUTPUT_BYTES)
    };
    let (bounded, omitted) = truncate_output_for_display(output, max_lines, max_bytes);
    let line_count = output.lines().count().max(1);
    let title = if card.is_error {
        "Error Output"
    } else {
        "Output"
    };
    let meta = if line_count == 1 {
        "1 line".to_owned()
    } else {
        format!("{line_count} lines")
    };

    let mut section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if card.is_error {
                                    theme.danger
                                } else {
                                    theme.text_secondary
                                })
                                .child(title),
                        )
                        .child(
                            div()
                                .font_family(MedalTheme::mono_font())
                                .text_size(MedalTheme::text_xs())
                                .text_color(theme.text_muted)
                                .child(SharedString::from(meta)),
                        ),
                )
                .child(chrome::copy_button_with_feedback(
                    ("tool-copy-out", card.item_id),
                    "Copy",
                    output.to_owned(),
                    theme,
                    cx,
                )),
        )
        .child(render_mono_code_box(
            ("tool-out-box", card.item_id),
            &bounded,
            card.is_error,
            theme,
        ));

    if omitted > 0 {
        let noun = if omitted == 1 { "line" } else { "lines" };
        section = section.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "+{omitted} more {noun} (use Copy for full output)"
                ))),
        );
    }

    section.into_any_element()
}

fn render_mono_code_box(
    id: impl Into<ElementId>,
    text: &str,
    is_error: bool,
    theme: &MedalTheme,
) -> AnyElement {
    let root_id: ElementId = id.into();
    let mono_font = font(MedalTheme::mono_font());
    let fg = if is_error {
        theme.danger
    } else {
        theme.text_primary
    };
    let border = if is_error {
        theme.danger.opacity(0.35)
    } else {
        theme.border_subtle
    };

    let mut content = div()
        .id(root_id.clone())
        .w_full()
        .overflow_x_scroll()
        .px(MedalTheme::space_3())
        .py(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(border)
        .flex()
        .flex_col()
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs())
        .line_height(relative(1.45))
        .text_color(fg);

    if text.is_empty() {
        return content.child(div().child(" ")).into_any_element();
    }

    let normalized = normalize_mono_display(text);
    let run = TextRun {
        len: normalized.len(),
        font: mono_font,
        color: fg,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let sel_id = ElementId::NamedChild(Box::new(root_id), SharedString::new_static("sel"));
    content = content.child(SelectableText::new(
        sel_id,
        SharedString::from(normalized),
        vec![run],
        theme.selection_bg,
    ));

    content.into_any_element()
}

fn normalize_mono_display(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, raw_line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let clean = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if clean.contains('\t') {
            out.push_str(&clean.replace('\t', "    "));
        } else {
            out.push_str(clean);
        }
    }
    out
}

fn spill_banner_parts(
    card: &ToolCardState,
    file_label: &str,
    size_hint: &str,
    spill_state: Option<&SpillOutputState>,
    theme: &MedalTheme,
    on_load_spill: Option<ToolCardCallback>,
) -> (String, gpui::Hsla, Option<AnyElement>) {
    match spill_state {
        None => {
            let mut btn = chrome::button(
                ("tool-load-spill", card.item_id),
                "Load full output",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            );
            if let Some(cb) = on_load_spill {
                btn = btn.on_click(move |_event, window, cx| {
                    cb(window, cx);
                });
            }
            (
                format!("Truncated ({size_hint})"),
                theme.text_secondary,
                Some(btn.into_any_element()),
            )
        }
        Some(SpillOutputState::Loading) => (
            format!("Loading {file_label}…"),
            theme.accent,
            Some(chrome::badge("Loading", BadgeTone::Accent, theme).into_any_element()),
        ),
        Some(SpillOutputState::Loaded {
            total_bytes,
            capped,
            ..
        }) => {
            let total_label = format_bytes_u64(*total_bytes);
            let cap_label =
                format_bytes_u64(u64::try_from(MAX_SPILL_PREVIEW_BYTES).unwrap_or(256 * 1024));
            let desc = if *capped {
                format!("Preview {cap_label} / {total_label}")
            } else {
                format!("Loaded {total_label}")
            };
            (
                desc,
                theme.success,
                Some(chrome::badge("Loaded", BadgeTone::Success, theme).into_any_element()),
            )
        }
        Some(SpillOutputState::Error(err)) => {
            let mut retry_btn = chrome::button(
                ("tool-retry-spill", card.item_id),
                "Retry",
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                theme,
            );
            if let Some(cb) = on_load_spill {
                retry_btn = retry_btn.on_click(move |_event, window, cx| {
                    cb(window, cx);
                });
            }
            (
                format!("{err} ({file_label})"),
                theme.danger,
                Some(retry_btn.into_any_element()),
            )
        }
    }
}

fn render_spill_banner(
    card: &ToolCardState,
    spill_path: &str,
    spill_state: Option<&SpillOutputState>,
    theme: &MedalTheme,
    on_load_spill: Option<ToolCardCallback>,
) -> AnyElement {
    let file_label = Path::new(spill_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(spill_path);
    let size_hint = card.original_output_bytes.map_or_else(
        || "large output".to_owned(),
        |bytes| format_bytes_u64(u64::try_from(bytes).unwrap_or(u64::MAX)),
    );
    let (notice_text, notice_color, action_el) = spill_banner_parts(
        card,
        file_label,
        &size_hint,
        spill_state,
        theme,
        on_load_spill,
    );

    let mut bar = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(px(10.0))
        .py(px(6.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_sidebar)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(MedalTheme::text_xs())
                .text_color(notice_color)
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(notice_text)),
        );

    if let Some(action) = action_el {
        bar = bar.child(action);
    }

    bar.into_any_element()
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn formats_durations_and_byte_sizes_cleanly() {
        assert_eq!(format_duration_ms(0), "0ms");
        assert_eq!(format_duration_ms(42), "42ms");
        assert_eq!(format_duration_ms(999), "999ms");
        assert_eq!(format_duration_ms(1_000), "1.0s");
        assert_eq!(format_duration_ms(1_480), "1.4s");
        assert_eq!(format_duration_ms(65_000), "1m 5s");

        assert_eq!(format_bytes_u64(512), "512 B");
        assert_eq!(format_bytes_u64(1024), "1.0 KB");
        assert_eq!(format_bytes_u64(15_360), "15.0 KB");
        assert_eq!(format_bytes_u64(2 * 1024 * 1024), "2.0 MB");
    }

    #[test]
    fn read_spill_preview_handles_missing_small_and_capped_files() {
        let missing = read_spill_preview("/nonexistent/medal-desktop-spill-does-not-exist.txt");
        assert!(matches!(missing, SpillOutputState::Error(_)));

        let empty_path = read_spill_preview("   ");
        assert!(matches!(empty_path, SpillOutputState::Error(_)));

        let mut tmp = tempfile::NamedTempFile::new().expect("create temp spill file");
        writeln!(tmp, "line 1\nline 2").expect("write temp spill file");
        let loaded = read_spill_preview(tmp.path().to_str().expect("utf8 path"));
        match loaded {
            SpillOutputState::Loaded {
                content,
                total_bytes,
                capped,
            } => {
                assert!(content.contains("line 1"));
                assert!(content.contains("line 2"));
                assert_eq!(total_bytes, u64::try_from(content.len()).unwrap());
                assert!(!capped);
            }
            other => panic!("expected Loaded spill output, got {other:?}"),
        }

        let mut big = tempfile::NamedTempFile::new().expect("create large temp spill file");
        let payload = vec![b'a'; MAX_SPILL_PREVIEW_BYTES + 1024];
        big.write_all(&payload).expect("write large spill file");
        let loaded_big = read_spill_preview(big.path().to_str().expect("utf8 path"));
        match loaded_big {
            SpillOutputState::Loaded {
                content,
                total_bytes,
                capped,
            } => {
                assert_eq!(content.len(), MAX_SPILL_PREVIEW_BYTES);
                assert_eq!(
                    total_bytes,
                    u64::try_from(MAX_SPILL_PREVIEW_BYTES + 1024).unwrap()
                );
                assert!(capped);
            }
            other => panic!("expected capped Loaded spill output, got {other:?}"),
        }
    }

    #[test]
    fn truncate_output_for_display_bounds_lines_and_utf8_bytes() {
        let text = "line1\nline2\nline3\nline4";
        let (shown, omitted) = truncate_output_for_display(text, 2, 1024);
        assert_eq!(shown, "line1\nline2");
        assert_eq!(omitted, 2);

        let cjk = "你好世界测试文本\n第二行";
        let (bounded, omitted_cjk) = truncate_output_for_display(cjk, 10, 7);
        assert!(bounded.starts_with("你好"));
        assert!(bounded.ends_with('…'));
        assert_eq!(omitted_cjk, 1);
    }

    #[test]
    fn maps_known_and_unknown_tool_icons() {
        assert_eq!(tool_icon("read_file"), IconName::FileText);
        assert_eq!(tool_icon("edit_file"), IconName::Pencil);
        assert_eq!(tool_icon("shell_exec"), IconName::Terminal);
        assert_eq!(tool_icon("glob"), IconName::Folder);
        assert_eq!(tool_icon("grep"), IconName::Search);
        assert_eq!(tool_icon("todo_write"), IconName::ListChecks);
        assert_eq!(tool_icon("ask_user"), IconName::HelpCircle);
        assert_eq!(tool_icon("spawn_subagent"), IconName::Cpu);
        assert_eq!(tool_icon("web_search"), IconName::Globe);
        assert_eq!(tool_icon("custom_mcp_tool"), IconName::Wrench);
    }
}
