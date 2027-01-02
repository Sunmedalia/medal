//! Tasks & Context inspector tab displaying structured `todo_write` task progress, a segmented
//! context-budget bar with compaction trigger marker, cumulative token/cache/cost metrics, and a
//! manual compaction control.

use gpui::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, StrikethroughStyle,
    Styled as _, StyledText, TextRun, div, font, px, relative, rgb,
};
use medal_core::{ContextBreakdown, SessionStatus};
use medal_protocol::{TodoItem, TodoStatus, TokenUsage};

use crate::runtime::protocol::UiCommand;
use crate::theme::MedalTheme;
use crate::ui::inspector::{InspectorEvent, InspectorView, disabled_button};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, chrome};

/// Aggregated completion statistics for the active branch's structured [`TodoItem`] list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TodoProgressSummary {
    /// Total number of todo items (including cancelled items).
    pub total: usize,
    /// Items marked [`TodoStatus::Completed`].
    pub completed: usize,
    /// Items marked [`TodoStatus::InProgress`].
    pub in_progress: usize,
    /// Items marked [`TodoStatus::Pending`].
    pub pending: usize,
    /// Items marked [`TodoStatus::Cancelled`].
    pub cancelled: usize,
}

impl TodoProgressSummary {
    /// Summarize a slice of [`TodoItem`] entries into completion counts.
    pub fn from_todos(todos: &[TodoItem]) -> Self {
        let mut summary = Self {
            total: todos.len(),
            ..Self::default()
        };
        for item in todos {
            match item.status {
                TodoStatus::Pending => summary.pending = summary.pending.saturating_add(1),
                TodoStatus::InProgress => {
                    summary.in_progress = summary.in_progress.saturating_add(1);
                }
                TodoStatus::Completed => summary.completed = summary.completed.saturating_add(1),
                TodoStatus::Cancelled => summary.cancelled = summary.cancelled.saturating_add(1),
            }
        }
        summary
    }

    /// Number of non-cancelled items counted toward active task progress.
    pub const fn active_total(&self) -> usize {
        self.total.saturating_sub(self.cancelled)
    }

    /// Fractional completion progress in `0.0..=1.0`.
    ///
    /// Cancelled tasks are excluded from the active denominator; if every task is cancelled,
    /// returns `1.0`. Returns `0.0` when the task list is empty.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn completion_ratio(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        let active = self.active_total();
        if active == 0 {
            return 1.0;
        }
        ((self.completed as f64) / (active as f64)).clamp(0.0, 1.0) as f32
    }

    /// Rounded completion percentage in `0..=100`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn completion_percent(&self) -> u8 {
        (f64::from(self.completion_ratio()) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    }

    /// Compact badge text (e.g. `"2/5"`) shown on the Context tab and section header when tasks
    /// exist; returns `None` when the task list is empty.
    pub fn badge_label(&self) -> Option<String> {
        if self.total == 0 {
            return None;
        }
        let denom = self.active_total();
        if denom > 0 {
            Some(format!("{}/{denom}", self.completed))
        } else {
            Some(format!("{}/{}", self.completed, self.total))
        }
    }

    /// Returns `true` when at least one task exists and none remain pending or in progress.
    pub const fn is_all_done(&self) -> bool {
        self.total > 0 && self.pending == 0 && self.in_progress == 0
    }
}

/// Normalized horizontal bar segment proportions derived from a [`ContextBreakdown`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ContextBarSegments {
    /// System prompt portion of the bar (`0.0..=1.0`).
    pub system_fraction: f32,
    /// Tool schema definitions portion of the bar (`0.0..=1.0`).
    pub tools_fraction: f32,
    /// Compaction summary portion of the bar (`0.0..=1.0`).
    pub summary_fraction: f32,
    /// Active conversation history (`messages_tokens`) portion of the bar (`0.0..=1.0`).
    pub history_fraction: f32,
    /// Compaction trigger threshold marker position (`0.0..=1.0`).
    pub trigger_fraction: f32,
    /// Clamped overall utilization percentage (`0..=100`).
    pub utilization_percent: u8,
    /// Whether the breakdown has reached or exceeded the compaction threshold.
    pub needs_compaction: bool,
}

impl ContextBarSegments {
    /// Compute normalized segment widths and trigger marker position from `breakdown`.
    ///
    /// When the sum of bucket tokens exceeds `context_window`, the four segments scale down
    /// proportionally so their combined width never overflows `1.0`.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn from_breakdown(breakdown: &ContextBreakdown) -> Self {
        if breakdown.context_window == 0 {
            return Self {
                needs_compaction: breakdown.needs_compaction,
                ..Self::default()
            };
        }

        let window = breakdown.context_window as f64;
        let bucket_sum = breakdown
            .system_prompt_tokens
            .saturating_add(breakdown.tools_tokens)
            .saturating_add(breakdown.compaction_summary_tokens)
            .saturating_add(breakdown.messages_tokens);
        let denom = window.max(bucket_sum as f64);

        let system_fraction = ((breakdown.system_prompt_tokens as f64) / denom).clamp(0.0, 1.0);
        let tools_fraction = ((breakdown.tools_tokens as f64) / denom).clamp(0.0, 1.0);
        let summary_fraction =
            ((breakdown.compaction_summary_tokens as f64) / denom).clamp(0.0, 1.0);
        let history_fraction = ((breakdown.messages_tokens as f64) / denom).clamp(0.0, 1.0);

        let trigger_fraction =
            ((breakdown.compaction_trigger_tokens as f64) / window).clamp(0.0, 1.0);
        let utilization_percent = breakdown.utilization_percent.min(100);

        Self {
            system_fraction: system_fraction as f32,
            tools_fraction: tools_fraction as f32,
            summary_fraction: summary_fraction as f32,
            history_fraction: history_fraction as f32,
            trigger_fraction: trigger_fraction as f32,
            utilization_percent,
            needs_compaction: breakdown.needs_compaction,
        }
    }

    /// Combined filled fraction (`0.0..=1.0`) across all four context buckets.
    pub fn total_used_fraction(&self) -> f32 {
        (self.system_fraction + self.tools_fraction + self.summary_fraction + self.history_fraction)
            .clamp(0.0, 1.0)
    }
}

/// Compute the prompt-cache read hit rate percentage (`0.0..=100.0`) from cumulative [`TokenUsage`].
///
/// Returns `None` when no input tokens have been recorded yet.
#[allow(clippy::cast_precision_loss)]
pub fn cache_hit_rate_percent(usage: TokenUsage) -> Option<f64> {
    let total_input = usage.total_input_tokens();
    if total_input == 0 {
        return None;
    }
    let ratio = (usage.cache_read_tokens as f64) / (total_input as f64);
    Some((ratio * 100.0).clamp(0.0, 100.0))
}

/// Format the prompt-cache read hit rate as a clean percentage (e.g. `"78.4%"`, or `"—"` when no
/// input tokens exist yet).
pub fn format_cache_hit_rate(usage: TokenUsage) -> String {
    match cache_hit_rate_percent(usage) {
        Some(pct) => format!("{pct:.1}%"),
        None => "—".to_owned(),
    }
}

/// Format a token count concisely (`"842"`, `"12.4k"`, `"1.2M"`).
#[allow(clippy::cast_precision_loss)]
pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", (tokens as f64) / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", (tokens as f64) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Format an optional estimated session USD cost with adaptive decimal precision.
pub fn format_cost_usd(cost_usd: Option<f64>) -> String {
    let Some(cost) = cost_usd else {
        return "—".to_owned();
    };
    if !cost.is_finite() || cost < 0.0 {
        return "—".to_owned();
    }
    if cost == 0.0 {
        "$0.00".to_owned()
    } else if cost < 0.01 {
        format!("${cost:.4}")
    } else if cost < 1.0 {
        format!("${cost:.3}")
    } else {
        format!("${cost:.2}")
    }
}

/// Render the Tasks & Context inspector tab for [`InspectorView`].
pub(super) fn render_context_tab(
    view: &InspectorView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let (todos, status, cumulative_usage, estimated_cost_usd, is_busy) = {
        let vm = view.session().read(cx);
        (
            vm.model.todos.clone(),
            vm.model.status.clone(),
            vm.model.cumulative_usage,
            vm.model.estimated_cost_usd,
            vm.model.is_busy,
        )
    };

    let effective_usage = status
        .as_ref()
        .map_or(cumulative_usage, |s| s.cumulative_usage);
    let needs_compaction = status.as_ref().is_some_and(|s| s.context.needs_compaction);

    div()
        .id("inspector-context-scroll")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_3())
        .p(MedalTheme::space_3())
        .child(render_todos_section(&todos, theme))
        .child(chrome::divider(theme))
        .child(render_context_budget_section(
            status.as_ref(),
            effective_usage,
            estimated_cost_usd,
            theme,
            cx,
        ))
        .child(chrome::divider(theme))
        .child(render_compaction_section(
            view,
            needs_compaction,
            is_busy,
            theme,
            cx,
        ))
        .into_any_element()
}

fn render_todos_section(todos: &[TodoItem], theme: &MedalTheme) -> Div {
    let summary = TodoProgressSummary::from_todos(todos);
    let badge_tone = if summary.is_all_done() {
        BadgeTone::Success
    } else if summary.in_progress > 0 {
        BadgeTone::Accent
    } else {
        BadgeTone::Neutral
    };

    let mut header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_muted)
                .child("ACTIVE TASKS"),
        );

    if let Some(label) = summary.badge_label() {
        header = header.child(chrome::pill(
            format!("{label} · {}%", summary.completion_percent()),
            badge_tone,
            theme,
        ));
    }

    let section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .child(header);

    if todos.is_empty() {
        return section.child(
            div()
                .w_full()
                .px(MedalTheme::space_3())
                .py(MedalTheme::space_3())
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_elevated)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("No active tasks yet. Structured checklist items created by the agent appear here."),
        );
    }

    let fill_color = if summary.is_all_done() {
        theme.success
    } else {
        theme.accent
    };
    let ratio = summary.completion_ratio();

    let progress_bar = div()
        .w_full()
        .h(px(5.0))
        .rounded_full()
        .bg(theme.bg_surface_active)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(ratio))
                .rounded_full()
                .bg(fill_color),
        );

    let mut list = div().w_full().flex().flex_col().gap(px(4.0));
    for item in todos {
        list = list.child(render_todo_row(item, theme));
    }

    section.child(progress_bar).child(list)
}

fn render_todo_row(item: &TodoItem, theme: &MedalTheme) -> Div {
    let (icon, icon_color, row_bg, row_border, text_el): (
        &'static str,
        Hsla,
        Hsla,
        Hsla,
        AnyElement,
    ) = match item.status {
        TodoStatus::Pending => (
            "○",
            theme.text_muted,
            theme.bg_elevated,
            theme.border_subtle,
            div()
                .text_size(MedalTheme::text_sm())
                .text_color(theme.text_primary)
                .child(SharedString::from(item.content.clone()))
                .into_any_element(),
        ),
        TodoStatus::InProgress => (
            "◐",
            theme.accent,
            theme.accent_subtle,
            theme.accent_border,
            div()
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .child(SharedString::from(item.content.clone()))
                .into_any_element(),
        ),
        TodoStatus::Completed => (
            "✓",
            theme.success,
            theme.bg_elevated,
            theme.border_subtle,
            render_strikethrough_text(&item.content, theme.text_muted, theme.success.opacity(0.70)),
        ),
        TodoStatus::Cancelled => (
            "×",
            theme.text_muted,
            theme.bg_elevated,
            theme.border_subtle,
            render_strikethrough_text(
                &item.content,
                theme.text_muted,
                theme.text_muted.opacity(0.65),
            ),
        ),
    };

    let mut row = div()
        .w_full()
        .flex()
        .items_start()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_2())
        .py(px(6.0))
        .rounded(MedalTheme::radius_md())
        .bg(row_bg)
        .border_1()
        .border_color(row_border)
        .child(
            div()
                .flex_shrink_0()
                .pt(px(1.0))
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(icon_color)
                .child(icon),
        )
        .child(div().flex_1().min_w_0().child(text_el));

    if item.status == TodoStatus::InProgress {
        row = row.child(chrome::badge("Active", BadgeTone::Accent, theme));
    } else if item.status == TodoStatus::Cancelled {
        row = row.child(chrome::badge("Cancelled", BadgeTone::Neutral, theme));
    }

    row
}

fn render_strikethrough_text(text: &str, text_color: Hsla, strike_color: Hsla) -> AnyElement {
    if text.is_empty() {
        return div().into_any_element();
    }
    let ui_font = font(MedalTheme::ui_font());
    let run = TextRun {
        len: text.len(),
        font: ui_font,
        color: text_color,
        background_color: None,
        underline: None,
        strikethrough: Some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(strike_color),
        }),
    };
    div()
        .text_size(MedalTheme::text_sm())
        .child(StyledText::new(SharedString::from(text.to_owned())).with_runs(vec![run]))
        .into_any_element()
}

fn summary_segment_color(theme: &MedalTheme) -> Hsla {
    if theme.is_dark {
        rgb(0xA7_8B_FA).into()
    } else {
        rgb(0x7C_3A_ED).into()
    }
}

fn render_context_budget_section(
    status: Option<&SessionStatus>,
    usage: TokenUsage,
    estimated_cost_usd: Option<f64>,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let refresh_btn = chrome::icon_button(
        "inspector-context-refresh",
        "↻",
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshStatus));
    }));

    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_muted)
                .child("CONTEXT BUDGET"),
        )
        .child(refresh_btn);

    let mut section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .child(header);

    if let Some(session_status) = status {
        section = section.child(render_breakdown_card(&session_status.context, theme));
    } else {
        section = section.child(
            div()
                .w_full()
                .px(MedalTheme::space_3())
                .py(MedalTheme::space_3())
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_elevated)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("Context breakdown will appear after the session status refreshes."),
        );
    }

    section.child(render_metrics_grid(
        status.map(|s| &s.context),
        usage,
        estimated_cost_usd,
        theme,
    ))
}

fn render_breakdown_card(breakdown: &ContextBreakdown, theme: &MedalTheme) -> Div {
    let segments = ContextBarSegments::from_breakdown(breakdown);
    let summary_color = summary_segment_color(theme);

    let mut card = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .p(MedalTheme::space_3())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(render_breakdown_headline(breakdown, segments, theme))
        .child(render_segmented_bar(segments, summary_color, theme))
        .child(render_breakdown_legend(breakdown, summary_color, theme));

    if segments.needs_compaction {
        card = card.child(
            div()
                .w_full()
                .px(MedalTheme::space_2())
                .py(px(5.0))
                .rounded(MedalTheme::radius_sm())
                .bg(theme.warning_subtle)
                .border_1()
                .border_color(theme.warning.opacity(0.4))
                .text_size(MedalTheme::text_xs())
                .text_color(theme.warning)
                .child(
                    "Compaction trigger reached — run manual compaction below to reclaim context.",
                ),
        );
    }

    card
}

fn render_breakdown_headline(
    breakdown: &ContextBreakdown,
    segments: ContextBarSegments,
    theme: &MedalTheme,
) -> Div {
    let util_color = if segments.utilization_percent >= 85 {
        theme.danger
    } else if segments.utilization_percent >= 70 {
        theme.warning
    } else {
        theme.success
    };

    div()
        .w_full()
        .flex()
        .items_baseline()
        .justify_between()
        .gap(MedalTheme::space_2())
        .child(
            div()
                .flex()
                .items_baseline()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(MedalTheme::text_lg())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(util_color)
                        .child(SharedString::from(format!(
                            "{}%",
                            segments.utilization_percent
                        ))),
                )
                .child(
                    div()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(format!(
                            "{} / {}",
                            format_compact_tokens(breakdown.total_estimated_tokens),
                            format_compact_tokens(breakdown.context_window),
                        ))),
                ),
        )
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "compact @ {}",
                    format_compact_tokens(breakdown.compaction_trigger_tokens)
                ))),
        )
}

fn render_segmented_bar(
    segments: ContextBarSegments,
    summary_color: Hsla,
    theme: &MedalTheme,
) -> Div {
    let trigger_color = if segments.needs_compaction {
        theme.danger
    } else {
        theme.warning
    };

    let mut bar_fill = div().size_full().flex().overflow_hidden().rounded_full();
    for (fraction, color) in [
        (segments.system_fraction, theme.info),
        (segments.tools_fraction, theme.accent),
        (segments.summary_fraction, summary_color),
        (segments.history_fraction, theme.success),
    ] {
        if fraction > 0.0 {
            bar_fill = bar_fill.child(div().h_full().w(relative(fraction)).bg(color));
        }
    }

    let mut bar_track = div()
        .relative()
        .w_full()
        .h(px(10.0))
        .rounded_full()
        .bg(theme.bg_surface_active)
        .child(bar_fill);

    if segments.trigger_fraction > 0.0 && segments.trigger_fraction < 1.0 {
        bar_track = bar_track.child(
            div()
                .absolute()
                .top(px(-2.0))
                .bottom(px(-2.0))
                .left(relative(segments.trigger_fraction))
                .w(px(2.0))
                .rounded_full()
                .bg(trigger_color),
        );
    }

    bar_track
}

fn render_breakdown_legend(
    breakdown: &ContextBreakdown,
    summary_color: Hsla,
    theme: &MedalTheme,
) -> Div {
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
                .gap(MedalTheme::space_2())
                .child(render_legend_item(
                    "System",
                    breakdown.system_prompt_tokens,
                    theme.info,
                    theme,
                ))
                .child(render_legend_item(
                    "Tools",
                    breakdown.tools_tokens,
                    theme.accent,
                    theme,
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(MedalTheme::space_2())
                .child(render_legend_item(
                    "Summary",
                    breakdown.compaction_summary_tokens,
                    summary_color,
                    theme,
                ))
                .child(render_legend_item(
                    "History",
                    breakdown.messages_tokens,
                    theme.success,
                    theme,
                )),
        )
}

fn render_legend_item(label: &'static str, tokens: u64, swatch: Hsla, theme: &MedalTheme) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    div()
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded(px(2.0))
                        .bg(swatch),
                )
                .child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_secondary)
                        .child(label),
                ),
        )
        .child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_primary)
                .child(SharedString::from(format_compact_tokens(tokens))),
        )
}

fn render_metrics_grid(
    breakdown: Option<&ContextBreakdown>,
    usage: TokenUsage,
    estimated_cost_usd: Option<f64>,
    theme: &MedalTheme,
) -> Div {
    let io_value = format!(
        "{} / {}",
        format_compact_tokens(usage.total_input_tokens()),
        format_compact_tokens(usage.output_tokens),
    );
    let io_sub = format!(
        "{} total tokens",
        format_compact_tokens(usage.total_tokens())
    );

    let cache_value = format_cache_hit_rate(usage);
    let cache_sub = format!(
        "R {} · W {}",
        format_compact_tokens(usage.cache_read_tokens),
        format_compact_tokens(usage.cache_write_tokens),
    );

    let cost_value = format_cost_usd(estimated_cost_usd);
    let cost_sub = if estimated_cost_usd.is_some() {
        "Cumulative estimate".to_owned()
    } else {
        "Pricing unavailable".to_owned()
    };

    let (source_value, source_sub) = match breakdown {
        Some(bd) => (
            bd.estimate_source.label().to_owned(),
            format!(
                "{} msgs · {} branch",
                bd.active_message_count, bd.active_entry_count
            ),
        ),
        None => ("—".to_owned(), "Awaiting status".to_owned()),
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .w_full()
                .flex()
                .gap(px(6.0))
                .child(render_metric_tile(
                    "Input / Output",
                    io_value,
                    io_sub,
                    theme,
                ))
                .child(render_metric_tile(
                    "Prompt Cache",
                    cache_value,
                    cache_sub,
                    theme,
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .gap(px(6.0))
                .child(render_metric_tile(
                    "Est. Session Cost",
                    cost_value,
                    cost_sub,
                    theme,
                ))
                .child(render_metric_tile(
                    "Estimate Source",
                    source_value,
                    source_sub,
                    theme,
                )),
        )
}

fn render_metric_tile(
    label: &'static str,
    value: String,
    caption: String,
    theme: &MedalTheme,
) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .whitespace_nowrap()
                .overflow_hidden()
                .child(SharedString::from(value)),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .whitespace_nowrap()
                .overflow_hidden()
                .child(SharedString::from(caption)),
        )
}

fn render_compaction_section(
    view: &InspectorView,
    needs_compaction: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let variant = if needs_compaction {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Secondary
    };

    let compact_btn: AnyElement = if is_busy {
        disabled_button("Compact Now", ButtonSize::Md, theme)
            .w_full()
            .into_any_element()
    } else {
        chrome::button(
            "inspector-compact-now",
            "Compact Now",
            variant,
            ButtonSize::Md,
            theme,
        )
        .w_full()
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.trigger_compact(cx);
        }))
        .into_any_element()
    };

    let mut section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_muted)
                .child("MANUAL COMPACTION"),
        )
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_secondary)
                .child(
                    "Summarize older turns into a checkpoint while keeping recent context intact.",
                ),
        )
        .child(view.compact_editor().clone())
        .child(compact_btn);

    if is_busy {
        section = section.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("Compaction is disabled while a turn is running."),
        );
    }

    section
}

#[cfg(test)]
mod tests {
    use medal_core::TokenEstimateSource;

    use super::*;

    fn sample_breakdown(
        system: u64,
        tools: u64,
        summary: u64,
        history: u64,
        window: u64,
        trigger: u64,
    ) -> ContextBreakdown {
        let total = system + tools + summary + history;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let util = if window == 0 {
            0
        } else {
            ((total as f64 / window as f64) * 100.0).round().min(100.0) as u8
        };
        ContextBreakdown {
            system_prompt_tokens: system,
            tools_tokens: tools,
            compaction_summary_tokens: summary,
            messages_tokens: history,
            total_estimated_tokens: total,
            estimate_source: TokenEstimateSource::AnchoredUsage,
            context_window: window,
            effective_input_limit: window.saturating_sub(8_192),
            compaction_trigger_tokens: trigger,
            utilization_percent: util,
            needs_compaction: total >= trigger && trigger > 0,
            checkpoint_id: None,
            active_message_count: 12,
            active_entry_count: 24,
            total_dag_entries: 30,
        }
    }

    #[test]
    fn context_bar_segments_computes_proportional_widths_and_trigger() {
        let bd = sample_breakdown(10_000, 20_000, 5_000, 45_000, 200_000, 160_000);
        let segs = ContextBarSegments::from_breakdown(&bd);

        assert!((segs.system_fraction - 0.05).abs() < 1e-5);
        assert!((segs.tools_fraction - 0.10).abs() < 1e-5);
        assert!((segs.summary_fraction - 0.025).abs() < 1e-5);
        assert!((segs.history_fraction - 0.225).abs() < 1e-5);
        assert!((segs.total_used_fraction() - 0.40).abs() < 1e-5);
        assert!((segs.trigger_fraction - 0.80).abs() < 1e-5);
        assert_eq!(segs.utilization_percent, 40);
        assert!(!segs.needs_compaction);
    }

    #[test]
    fn context_bar_segments_handles_zero_window_and_over_budget_clamping() {
        let zero = sample_breakdown(1_000, 1_000, 0, 2_000, 0, 0);
        let zero_segs = ContextBarSegments::from_breakdown(&zero);
        assert!(zero_segs.system_fraction.abs() < f32::EPSILON);
        assert!(zero_segs.total_used_fraction().abs() < f32::EPSILON);
        assert_eq!(zero_segs.utilization_percent, 0);

        // Over-budget: sum is 250k against a 200k window -> normalized to 1.0 total without overflow.
        let over = sample_breakdown(50_000, 50_000, 25_000, 125_000, 200_000, 160_000);
        let over_segs = ContextBarSegments::from_breakdown(&over);
        assert!((over_segs.system_fraction - 0.20).abs() < 1e-5);
        assert!((over_segs.tools_fraction - 0.20).abs() < 1e-5);
        assert!((over_segs.summary_fraction - 0.10).abs() < 1e-5);
        assert!((over_segs.history_fraction - 0.50).abs() < 1e-5);
        assert!((over_segs.total_used_fraction() - 1.0).abs() < 1e-5);
        assert_eq!(over_segs.utilization_percent, 100);
        assert!(over_segs.needs_compaction);
    }

    #[test]
    fn cache_hit_rate_and_token_cost_formatting() {
        assert_eq!(format_cache_hit_rate(TokenUsage::default()), "—");
        assert!(cache_hit_rate_percent(TokenUsage::default()).is_none());

        let partial = TokenUsage {
            input_tokens: 1_500,
            output_tokens: 800,
            cache_read_tokens: 8_000,
            cache_write_tokens: 500,
        };
        assert_eq!(format_cache_hit_rate(partial), "80.0%");

        let full = TokenUsage {
            input_tokens: 0,
            output_tokens: 100,
            cache_read_tokens: 12_000,
            cache_write_tokens: 0,
        };
        assert_eq!(format_cache_hit_rate(full), "100.0%");

        assert_eq!(format_compact_tokens(0), "0");
        assert_eq!(format_compact_tokens(999), "999");
        assert_eq!(format_compact_tokens(1_250), "1.2k");
        assert_eq!(format_compact_tokens(1_500_000), "1.5M");

        assert_eq!(format_cost_usd(None), "—");
        assert_eq!(format_cost_usd(Some(f64::NAN)), "—");
        assert_eq!(format_cost_usd(Some(-0.5)), "—");
        assert_eq!(format_cost_usd(Some(0.0)), "$0.00");
        assert_eq!(format_cost_usd(Some(0.0042)), "$0.0042");
        assert_eq!(format_cost_usd(Some(0.125)), "$0.125");
        assert_eq!(format_cost_usd(Some(2.5)), "$2.50");
    }

    #[test]
    fn todo_progress_summary_calculations() {
        let empty = TodoProgressSummary::from_todos(&[]);
        assert_eq!(empty.total, 0);
        assert!(empty.completion_ratio().abs() < f32::EPSILON);
        assert_eq!(empty.completion_percent(), 0);
        assert_eq!(empty.badge_label(), None);
        assert!(!empty.is_all_done());

        let mixed = TodoProgressSummary::from_todos(&[
            TodoItem {
                id: "1".to_owned(),
                content: "Design inspector".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "2".to_owned(),
                content: "Implement tabs".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "3".to_owned(),
                content: "Add unit tests".to_owned(),
                status: TodoStatus::InProgress,
            },
            TodoItem {
                id: "4".to_owned(),
                content: "Verify clippy".to_owned(),
                status: TodoStatus::Pending,
            },
            TodoItem {
                id: "5".to_owned(),
                content: "Dropped step".to_owned(),
                status: TodoStatus::Cancelled,
            },
        ]);
        assert_eq!(mixed.total, 5);
        assert_eq!(mixed.completed, 2);
        assert_eq!(mixed.in_progress, 1);
        assert_eq!(mixed.pending, 1);
        assert_eq!(mixed.cancelled, 1);
        assert_eq!(mixed.active_total(), 4);
        assert!((mixed.completion_ratio() - 0.5).abs() < 1e-5);
        assert_eq!(mixed.completion_percent(), 50);
        assert_eq!(mixed.badge_label().as_deref(), Some("2/4"));
        assert!(!mixed.is_all_done());

        let done = TodoProgressSummary::from_todos(&[
            TodoItem {
                id: "1".to_owned(),
                content: "Done".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "2".to_owned(),
                content: "Skipped".to_owned(),
                status: TodoStatus::Cancelled,
            },
        ]);
        assert!(done.is_all_done());
        assert_eq!(done.completion_percent(), 100);
        assert_eq!(done.badge_label().as_deref(), Some("1/1"));
    }
}
