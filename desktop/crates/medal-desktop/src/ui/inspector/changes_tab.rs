//! Changes & Diff inspector tab displaying tracked workspace edits, turn-range filtering,
//! restore actions, and a cached unified diff preview pane with explicit loading/error states.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use medal_protocol::PolicyMode;

use crate::runtime::protocol::{ChangeRowView, ChangeStatusView, ChangesSummaryView, UiCommand};
use crate::state::types::{ConfirmAction, DesktopTranscriptItem};
use crate::theme::MedalTheme;
use crate::ui::inspector::{
    InspectorEvent, InspectorView, disabled_button, disabled_icon_label_button, icon_label_button,
};
use crate::ui::primitives::diff_view::{
    DiffExpandHandler, ScrollableDiffIds, parse_unified_diff_cached, render_scrollable_parsed_diff,
};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, IconName, ScrollbarState, chrome, icons,
};

/// Maximum diff lines displayed inside the inspector unified diff pane before clicking
/// `"Show all N lines"`.
pub const INSPECTOR_DIFF_MAX_LINES: usize = 400;

/// Aggregate status breakdown of tracked workspace file changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangesCounts {
    /// Total tracked files in the current change report.
    pub total: usize,
    /// Files matching their post-edit snapshot and eligible for clean restore.
    pub ready: usize,
    /// Files already matching their pre-edit snapshot.
    pub restored: usize,
    /// Files modified externally or with an interrupted edit chain.
    pub conflict: usize,
}

impl ChangesCounts {
    /// Compute per-status file counts from a [`ChangesSummaryView`].
    pub fn from_summary(summary: &ChangesSummaryView) -> Self {
        let mut counts = Self {
            total: summary.rows.len(),
            ..Self::default()
        };
        for row in &summary.rows {
            match row.status {
                ChangeStatusView::Ready => counts.ready = counts.ready.saturating_add(1),
                ChangeStatusView::Restored => counts.restored = counts.restored.saturating_add(1),
                ChangeStatusView::Conflict => counts.conflict = counts.conflict.saturating_add(1),
            }
        }
        counts
    }
}

/// Format the headline count string for modified files in the Changes header.
pub fn format_modified_summary(count: usize) -> String {
    match count {
        0 => "No files modified".to_owned(),
        1 => "1 file modified".to_owned(),
        n => format!("{n} files modified"),
    }
}

/// Format compact edit-count and turn-span metadata for a [`ChangeRowView`].
pub fn format_edit_meta(row: &ChangeRowView) -> String {
    let edits = if row.edit_count == 1 {
        "1 edit".to_owned()
    } else {
        format!("{} edits", row.edit_count)
    };
    let turns = if row.first_turn == row.last_turn {
        format!("T{}", row.first_turn)
    } else {
        format!("T{}–T{}", row.first_turn, row.last_turn)
    };
    format!("{edits} · {turns}")
}

/// Split a workspace-relative path into an optional parent prefix (`"dir/sub/"`) and basename
/// (`"file.rs"`) for visual emphasis in compact inspector rows.
pub fn split_display_path(path: &Path) -> (Option<String>, String) {
    let full = path.display().to_string();
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return (None, full);
    };
    let parent = path
        .parent()
        .map(|p| p.display().to_string())
        .filter(|s| !s.is_empty());
    let dir_prefix = parent.map(|p| format!("{p}/"));
    (dir_prefix, file_name.to_owned())
}

/// Collect exact per-file `(+added, -removed)` hints for single-edit rows from transcript tool
/// cards and override with exact cached `ParsedDiff` totals when a diff is loaded.
fn collect_row_diff_stats<'a>(
    items: &'a [DesktopTranscriptItem],
    loaded_diff: Option<&'a (String, String)>,
    loaded_stats: Option<(usize, usize)>,
) -> HashMap<&'a str, (usize, usize)> {
    let mut stats: HashMap<&'a str, (usize, usize)> = HashMap::new();
    for item in items {
        if let DesktopTranscriptItem::ToolCall(card) = item
            && (card.added_lines > 0 || card.removed_lines > 0)
            && let Some(target) = card.summary_target.as_deref()
        {
            let entry = stats.entry(target).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(card.added_lines);
            entry.1 = entry.1.saturating_add(card.removed_lines);
        }
    }
    if let (Some((path, _)), Some(exact)) = (loaded_diff, loaded_stats) {
        stats.insert(path.as_str(), exact);
    }
    stats
}

/// Render the Changes & Diff inspector tab for [`InspectorView`].
pub(super) fn render_changes_tab(
    view: &InspectorView,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    // Borrow directly from `SessionModel` without cloning `changes` or `loaded_change_diff`.
    let vm = view.session().read(cx);
    let model = &vm.model;
    let changes = &model.changes;
    let from_turn = model.changes_from_turn.max(1);
    let selected_index = vm.selected_change_index;
    let loaded_diff = model.loaded_change_diff.as_ref();
    let diff_loading = model.change_diff_loading;
    let diff_error = model.change_diff_error.as_deref();
    let is_read_only = model.policy_mode == PolicyMode::Plan;
    let is_busy = model.is_busy;

    let max_turn = model
        .rewind_points
        .iter()
        .map(|p| p.turn_index)
        .chain(changes.rows.iter().map(|r| r.last_turn))
        .max()
        .unwrap_or(1)
        .max(from_turn);

    let counts = ChangesCounts::from_summary(changes);
    let confirming_forget = view.is_confirming_forget_restore();
    let diff_expanded = view.is_changes_diff_expanded();

    let max_lines = (!diff_expanded).then_some(INSPECTOR_DIFF_MAX_LINES);
    let parsed_loaded = loaded_diff.and_then(|(_, text)| {
        (!text.trim().is_empty()).then(|| parse_unified_diff_cached(text, max_lines))
    });
    let loaded_stats = parsed_loaded
        .as_ref()
        .map(|p| (p.added_lines, p.removed_lines));
    let row_stats = if changes.rows.is_empty() {
        HashMap::new()
    } else {
        collect_row_diff_stats(&model.items, loaded_diff, loaded_stats)
    };

    let mut root = div().size_full().flex().flex_col().overflow_hidden();

    if changes.has_pending_restore {
        root = root.child(render_pending_restore_banner(
            confirming_forget,
            is_busy,
            theme,
            cx,
        ));
    }

    root = root.child(render_summary_header(
        counts,
        from_turn,
        max_turn,
        changes.missing_snapshots,
        is_read_only,
        is_busy,
        theme,
        cx,
    ));

    if changes.rows.is_empty() {
        return root
            .child(render_empty_changes_state(from_turn, theme))
            .into_any_element();
    }

    let rows_list = render_changes_rows_list(
        changes,
        from_turn,
        selected_index,
        loaded_diff,
        loaded_stats,
        &row_stats,
        is_read_only,
        is_busy,
        theme,
        cx,
    );

    let selected_row = selected_index.and_then(|idx| changes.rows.iter().find(|r| r.index == idx));
    let selected_row_path = selected_row.map(|r| r.path.display().to_string());

    root.child(rows_list)
        .child(chrome::divider(theme))
        .child(render_diff_pane(
            &DiffPaneState {
                from_turn,
                selected_index,
                selected_row_path: selected_row_path.as_deref(),
                loaded_diff,
                parsed_loaded: parsed_loaded.as_deref(),
                loading: diff_loading,
                error: diff_error,
                scroll_handle: view.changes_diff_scroll(),
                scrollbar_state: view.changes_diff_scrollbar_state(),
            },
            theme,
            cx,
        ))
        .into_any_element()
}

fn render_empty_changes_state(from_turn: usize, theme: &MedalTheme) -> Div {
    let subtitle = if from_turn > 1 {
        "No tracked edits in this turn range."
    } else {
        "Session file edits appear here."
    };
    div()
        .flex_1()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(chrome::empty_state("No changes", subtitle, theme))
}

#[allow(clippy::too_many_arguments)]
fn render_changes_rows_list(
    changes: &ChangesSummaryView,
    from_turn: usize,
    selected_index: Option<usize>,
    loaded_diff: Option<&(String, String)>,
    loaded_stats: Option<(usize, usize)>,
    row_stats: &HashMap<&str, (usize, usize)>,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> impl IntoElement {
    let mut rows_list = div()
        .id("inspector-changes-list")
        .w_full()
        .max_h(px(260.0))
        .overflow_y_scroll()
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(MedalTheme::space_2());
    rows_list.style().restrict_scroll_to_axis = Some(true);

    for row in &changes.rows {
        let is_selected = selected_index == Some(row.index);
        let row_path_str = row.path.display().to_string();
        let line_stats = if loaded_diff.is_some_and(|(p, _)| p == &row_path_str) {
            loaded_stats
        } else if row.edit_count == 1 {
            row_stats.get(row_path_str.as_str()).copied()
        } else {
            None
        };
        rows_list = rows_list.child(render_change_row(
            row,
            from_turn,
            is_selected,
            line_stats,
            is_read_only,
            is_busy,
            theme,
            cx,
        ));
    }

    rows_list
}

struct DiffPaneState<'a> {
    from_turn: usize,
    selected_index: Option<usize>,
    selected_row_path: Option<&'a str>,
    loaded_diff: Option<&'a (String, String)>,
    parsed_loaded: Option<&'a crate::ui::primitives::diff_view::ParsedDiff>,
    loading: bool,
    error: Option<&'a str>,
    scroll_handle: &'a ScrollHandle,
    scrollbar_state: &'a ScrollbarState,
}

fn render_pending_restore_banner(
    confirming: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut actions = div().flex().items_center().gap(MedalTheme::space_2());

    if confirming {
        let confirm_btn = if is_busy {
            disabled_button("Confirm Forget", ButtonSize::Sm, theme).into_any_element()
        } else {
            chrome::button(
                "inspector-confirm-forget-restore",
                "Confirm Forget",
                ButtonVariant::Danger,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.set_confirming_forget_restore(false, cx);
                cx.emit(InspectorEvent::SendCommand(UiCommand::ForgetRestore));
            }))
            .into_any_element()
        };

        let cancel_btn = chrome::button(
            "inspector-cancel-forget-restore",
            "Cancel",
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.set_confirming_forget_restore(false, cx);
        }));

        actions = actions.child(confirm_btn).child(cancel_btn);
    } else {
        let forget_btn = if is_busy {
            disabled_button("Forget Checkpoint", ButtonSize::Sm, theme).into_any_element()
        } else {
            chrome::button(
                "inspector-forget-restore",
                "Forget Checkpoint",
                ButtonVariant::Danger,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.set_confirming_forget_restore(true, cx);
            }))
            .into_any_element()
        };
        actions = actions.child(forget_btn);
    }

    let detail = if confirming {
        "Abandon recovery checkpoint? Completed writes stay on disk."
    } else {
        "Previous restore was interrupted. Forget checkpoint to clear recovery state."
    };

    div()
        .w_full()
        .flex_shrink_0()
        .px(MedalTheme::space_2())
        .pt(MedalTheme::space_2())
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(MedalTheme::space_2())
                .rounded(MedalTheme::radius_md())
                .bg(theme.warning_subtle)
                .border_1()
                .border_color(theme.warning.opacity(0.45))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(icons::icon_xs(IconName::AlertTriangle, theme.warning))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.warning)
                                .child("Interrupted Restore"),
                        ),
                )
                .child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_secondary)
                        .child(detail),
                )
                .child(actions),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_summary_header(
    counts: ChangesCounts,
    from_turn: usize,
    max_turn: usize,
    missing_snapshots: usize,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let refresh_btn = chrome::svg_icon_button(
        "inspector-changes-refresh",
        IconName::RefreshCw,
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(move |this, _ev, _window, cx| {
        this.refresh_changes_from_turn(from_turn, cx);
    }));

    let mut right_controls = div().flex().items_center().gap(px(4.0)).child(refresh_btn);
    let restore_all_disabled =
        is_read_only || is_busy || counts.conflict > 0 || missing_snapshots > 0;

    if counts.ready > 0 {
        if restore_all_disabled {
            right_controls = right_controls.child(disabled_icon_label_button(
                IconName::RotateCcw,
                "Restore All",
                ButtonSize::Sm,
                theme,
            ));
        } else {
            let ready_count = counts.ready;
            right_controls = right_controls.child(
                icon_label_button(
                    "inspector-changes-restore-all",
                    IconName::RotateCcw,
                    "Restore All",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(move |_this, _ev, _window, cx| {
                    cx.emit(InspectorEvent::RequestConfirm(
                        ConfirmAction::RestoreAllFiles {
                            from_turn,
                            file_count: ready_count,
                        },
                    ));
                })),
            );
        }
    }

    let mut meta_row = div().flex().flex_wrap().items_center().gap(px(6.0)).child(
        div()
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_primary)
            .child(SharedString::from(format_modified_summary(counts.total))),
    );

    if is_read_only && counts.ready > 0 {
        meta_row = meta_row.child(chrome::badge("Plan · read-only", BadgeTone::Warning, theme));
    }

    let mut header = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .px(MedalTheme::space_3())
        .py(MedalTheme::space_2())
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(MedalTheme::space_2())
                .child(meta_row)
                .child(right_controls),
        );

    if max_turn > 1 {
        header = header.child(render_turn_range_selector(from_turn, max_turn, theme, cx));
    }

    let mut sub_notes = Vec::new();
    if is_busy && counts.ready > 0 {
        sub_notes.push("Restore disabled while agent is running".to_owned());
    }
    if counts.conflict > 0 {
        sub_notes.push(format!("{} conflict(s)", counts.conflict));
    }
    if missing_snapshots > 0 {
        sub_notes.push(format!("{missing_snapshots} missing snapshot(s)"));
    }
    if !sub_notes.is_empty() {
        header = header.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(sub_notes.join(" · "))),
        );
    }

    header
}

fn render_turn_range_selector(
    from_turn: usize,
    max_turn: usize,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut strip = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(4.0))
        .child(
            chrome::interactive_pill(
                "inspector-changes-range-all",
                "All turns",
                BadgeTone::Accent,
                from_turn == 1,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.refresh_changes_from_turn(1, cx);
            })),
        )
        .child(
            chrome::interactive_pill(
                "inspector-changes-range-last",
                format!("Last (T{max_turn})"),
                BadgeTone::Accent,
                from_turn == max_turn,
                theme,
            )
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.refresh_changes_from_turn(max_turn, cx);
            })),
        );

    if max_turn > 2 {
        let prev_turn = from_turn.saturating_sub(1).max(1);
        let next_turn = from_turn.saturating_add(1).min(max_turn);
        strip = strip
            .child(
                chrome::svg_icon_button_sized(
                    "inspector-changes-turn-prev",
                    IconName::ChevronLeft,
                    px(12.0),
                    ButtonVariant::Ghost,
                    theme,
                )
                .size(px(20.0))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    if prev_turn != from_turn {
                        this.refresh_changes_from_turn(prev_turn, cx);
                    }
                })),
            )
            .child(
                div()
                    .font_family(MedalTheme::mono_font())
                    .text_size(px(10.5))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(format!("T{from_turn}–T{max_turn}"))),
            )
            .child(
                chrome::svg_icon_button_sized(
                    "inspector-changes-turn-next",
                    IconName::ChevronRight,
                    px(12.0),
                    ButtonVariant::Ghost,
                    theme,
                )
                .size(px(20.0))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    if next_turn != from_turn {
                        this.refresh_changes_from_turn(next_turn, cx);
                    }
                })),
            );
    }

    strip
}

#[allow(clippy::too_many_arguments)]
fn render_change_row(
    row: &ChangeRowView,
    from_turn: usize,
    is_selected: bool,
    line_stats: Option<(usize, usize)>,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let row_index = row.index;
    let (row_bg, row_border, hover_bg) = if is_selected {
        (
            theme.bg_surface_active,
            theme.accent_border,
            theme.bg_surface_active,
        )
    } else {
        (
            theme.bg_elevated,
            theme.border_subtle,
            theme.bg_surface_hover,
        )
    };

    let select_target = div()
        .id(("inspector-change-select", row_index))
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.select_change_diff(from_turn, row_index, cx);
        }))
        .child(render_change_path_line(row, theme))
        .child(render_change_meta_strip(row, line_stats, theme));

    let mut container = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_2())
        .py(px(7.0))
        .rounded(MedalTheme::radius_md())
        .bg(row_bg)
        .border_1()
        .border_color(row_border)
        .hover(move |s| s.bg(hover_bg))
        .child(select_target);

    if row.status == ChangeStatusView::Ready {
        container = container.child(render_single_restore_button(
            row,
            from_turn,
            is_read_only,
            is_busy,
            theme,
            cx,
        ));
    }

    container
}

fn render_change_path_line(row: &ChangeRowView, theme: &MedalTheme) -> Div {
    let (dir_prefix, file_name) = split_display_path(&row.path);
    let (status_label, status_tone) = match row.status {
        ChangeStatusView::Ready => ("Ready", BadgeTone::Success),
        ChangeStatusView::Restored => ("Restored", BadgeTone::Info),
        ChangeStatusView::Conflict => ("Conflict", BadgeTone::Danger),
    };

    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(5.0))
                .overflow_hidden()
                .child(icons::icon_xs(IconName::FileDiff, theme.text_muted))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_baseline()
                        .gap(px(3.0))
                        .overflow_hidden()
                        .child(
                            div()
                                .text_size(MedalTheme::text_sm())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_primary)
                                .whitespace_nowrap()
                                .child(SharedString::from(file_name)),
                        )
                        .when_some(dir_prefix, |el, prefix| {
                            el.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(prefix)),
                            )
                        }),
                ),
        )
        .child(chrome::badge(status_label, status_tone, theme))
}

fn render_change_meta_strip(
    row: &ChangeRowView,
    line_stats: Option<(usize, usize)>,
    theme: &MedalTheme,
) -> Div {
    let mut meta_strip = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child(SharedString::from(format_edit_meta(row)));

    if let Some((added, removed)) = line_stats
        && (added > 0 || removed > 0)
    {
        meta_strip = meta_strip.child(render_diff_stat_pill(added, removed, theme));
    }

    if row.is_created {
        meta_strip = meta_strip.child(chrome::badge("new", BadgeTone::Accent, theme));
    }
    if row.interrupted {
        meta_strip = meta_strip.child(chrome::badge("external edit", BadgeTone::Warning, theme));
    }
    meta_strip
}

pub(super) fn render_diff_stat_pill(added: usize, removed: usize, theme: &MedalTheme) -> Div {
    let mut pill = div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(4.0))
        .font_family(MedalTheme::mono_font())
        .text_size(px(10.5))
        .font_weight(FontWeight::MEDIUM);
    if added > 0 {
        pill = pill.child(
            div()
                .text_color(theme.diff_add_fg)
                .child(SharedString::from(format!("+{added}"))),
        );
    }
    if removed > 0 {
        pill = pill.child(
            div()
                .text_color(theme.diff_del_fg)
                .child(SharedString::from(format!("-{removed}"))),
        );
    }
    pill
}

fn render_single_restore_button(
    row: &ChangeRowView,
    from_turn: usize,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    if is_read_only || is_busy {
        return disabled_icon_label_button(IconName::RotateCcw, "Restore", ButtonSize::Sm, theme)
            .into_any_element();
    }
    let row_index = row.index;
    let restore_path = row.path.display().to_string();
    icon_label_button(
        ("inspector-change-restore", row_index),
        IconName::RotateCcw,
        "Restore",
        ButtonVariant::Ghost,
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(move |_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::RequestConfirm(
            ConfirmAction::RestoreSingleFile {
                from_turn,
                index: row_index,
                path: restore_path.clone(),
            },
        ));
    }))
    .into_any_element()
}

fn render_diff_pane(
    state: &DiffPaneState<'_>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    div()
        .flex_1()
        .min_h(px(160.0))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(render_diff_pane_header(state, theme, cx))
        .child(render_diff_pane_body(state, theme, cx))
}

fn render_diff_pane_header(
    state: &DiffPaneState<'_>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let title = state
        .loaded_diff
        .map(|(path, _)| path.as_str())
        .or(state.selected_row_path)
        .unwrap_or("Diff Preview");

    let mut header_right = div().flex_shrink_0().flex().items_center().gap(px(5.0));
    if let Some(parsed) = state.parsed_loaded
        && (parsed.added_lines > 0 || parsed.removed_lines > 0)
    {
        header_right = header_right.child(render_diff_stat_pill(
            parsed.added_lines,
            parsed.removed_lines,
            theme,
        ));
    }
    if let Some((_, diff_text)) = state.loaded_diff
        && !diff_text.trim().is_empty()
    {
        header_right = header_right.child(chrome::copy_button_with_feedback(
            "inspector-change-diff-copy",
            "Copy",
            diff_text.clone(),
            theme,
            cx,
        ));
    } else {
        header_right = header_right.child(chrome::badge("Diff", BadgeTone::Neutral, theme));
    }

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_3())
        .py(px(6.0))
        .bg(theme.bg_sidebar)
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(5.0))
                .overflow_hidden()
                .child(icons::icon_xs(IconName::Diff, theme.text_muted))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(title.to_owned())),
                ),
        )
        .child(header_right)
}

fn render_diff_pane_error(
    state: &DiffPaneState<'_>,
    err: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    let retry_btn = state.selected_index.map(|idx| {
        let from_turn = state.from_turn;
        icon_label_button(
            "inspector-change-diff-retry",
            IconName::RotateCcw,
            "Retry",
            ButtonVariant::Secondary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.select_change_diff(from_turn, idx, cx);
        }))
    });
    div()
        .id("inspector-change-diff-error")
        .debug_selector(|| "inspector-change-diff-error".into())
        .flex_1()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(MedalTheme::space_2())
        .p(MedalTheme::space_3())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.danger)
                .child(icons::icon_sm(IconName::AlertTriangle, theme.danger))
                .child("Failed to load diff"),
        )
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_secondary)
                .child(SharedString::from(err.to_owned())),
        )
        .children(retry_btn)
        .into_any_element()
}

fn render_diff_pane_body(
    state: &DiffPaneState<'_>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    if state.loading {
        return div()
            .id("inspector-change-diff-loading")
            .debug_selector(|| "inspector-change-diff-loading".into())
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(icons::icon_xs(IconName::RefreshCw, theme.text_muted))
            .child("Loading diff…")
            .into_any_element();
    }

    if let Some(err) = state.error {
        return render_diff_pane_error(state, err, theme, cx);
    }

    if let Some(parsed) = state.parsed_loaded {
        let weak = cx.weak_entity();
        let on_expand: DiffExpandHandler = Arc::new(move |_window, cx| {
            let _ = weak.update(cx, super::InspectorView::expand_changes_diff);
        });
        return div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .p(MedalTheme::space_2())
            .overflow_hidden()
            .child(render_scrollable_parsed_diff(
                ScrollableDiffIds {
                    card: "inspector-diff",
                    viewport: "inspector-diff-scroll",
                    scrollbar_y: "inspector-diff-scrollbar-y",
                    scrollbar_x: "inspector-diff-scrollbar-x",
                },
                parsed,
                state.scroll_handle,
                state.scrollbar_state,
                theme,
                Some(on_expand),
            ))
            .into_any_element();
    }

    let (heading, subtitle) = if state.loaded_diff.is_some() {
        ("No diff content", "No textual diff available.")
    } else {
        ("Select a file", "Click a file above to preview its diff.")
    };
    div()
        .flex_1()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(chrome::empty_state(heading, subtitle, theme))
        .into_any_element()
}

/// Extension helper to cleanly attach optional children without pulling in `gpui::prelude`.
trait WhenSomeExt: Sized {
    fn when_some<T>(self, option: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        match option {
            Some(val) => f(self, val),
            None => self,
        }
    }
}

impl WhenSomeExt for Div {}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::runtime::protocol::BridgeEvent;
    use crate::state::SessionViewModel;
    use crate::state::types::{InspectorTab, TabId};

    fn sample_row(
        index: usize,
        path: &str,
        status: ChangeStatusView,
        first_turn: usize,
        last_turn: usize,
        edit_count: usize,
    ) -> ChangeRowView {
        ChangeRowView {
            index,
            path: PathBuf::from(path),
            status,
            first_turn,
            last_turn,
            edit_count,
            interrupted: false,
            is_created: false,
        }
    }

    #[test]
    fn changes_counts_tallies_all_statuses() {
        let summary = ChangesSummaryView {
            rows: vec![
                sample_row(1, "src/a.rs", ChangeStatusView::Ready, 1, 2, 3),
                sample_row(2, "src/b.rs", ChangeStatusView::Restored, 1, 1, 1),
                sample_row(3, "src/c.rs", ChangeStatusView::Conflict, 2, 4, 2),
                sample_row(4, "src/d.rs", ChangeStatusView::Ready, 3, 3, 1),
            ],
            missing_snapshots: 0,
            has_pending_restore: false,
            restored_count: 1,
        };
        let counts = ChangesCounts::from_summary(&summary);
        assert_eq!(counts.total, 4);
        assert_eq!(counts.ready, 2);
        assert_eq!(counts.restored, 1);
        assert_eq!(counts.conflict, 1);
    }

    #[test]
    fn format_modified_summary_and_edit_meta() {
        assert_eq!(format_modified_summary(0), "No files modified");
        assert_eq!(format_modified_summary(1), "1 file modified");
        assert_eq!(format_modified_summary(7), "7 files modified");

        let single = sample_row(1, "Cargo.toml", ChangeStatusView::Ready, 2, 2, 1);
        assert_eq!(format_edit_meta(&single), "1 edit · T2");

        let multi = sample_row(2, "src/lib.rs", ChangeStatusView::Ready, 2, 5, 4);
        assert_eq!(format_edit_meta(&multi), "4 edits · T2–T5");
    }

    #[test]
    fn split_display_path_handles_nested_and_root_files() {
        assert_eq!(
            split_display_path(Path::new("src/ui/inspector/mod.rs")),
            (Some("src/ui/inspector/".to_owned()), "mod.rs".to_owned())
        );
        assert_eq!(
            split_display_path(Path::new("Cargo.toml")),
            (None, "Cargo.toml".to_owned())
        );
    }

    #[gpui::test]
    fn changes_tab_dispatches_tagged_diff_and_renders_loading_and_error_states(
        cx: &mut TestAppContext,
    ) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let (inspector, vcx) = cx.add_window_view(|_window, cx| {
            InspectorView::new(session.clone(), InspectorTab::Changes, cx)
        });

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&emitted);
        let _sub = vcx.update(|_window, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ChangesUpdated {
                        from_turn: 2,
                        summary: ChangesSummaryView {
                            rows: vec![sample_row(
                                1,
                                "src/lib.rs",
                                ChangeStatusView::Ready,
                                2,
                                3,
                                2,
                            )],
                            missing_snapshots: 0,
                            has_pending_restore: false,
                            restored_count: 0,
                        },
                    },
                    cx,
                );
            });
            cx.subscribe(&inspector, move |_view, event: &InspectorEvent, _cx| {
                captured.borrow_mut().push(event.clone());
            })
        });

        // Selecting a row emits PreviewChangeDiffWithId and enters loading state.
        let req_id = vcx.update(|_window, cx| {
            inspector.update(cx, |view, cx| view.select_change_diff(2, 1, cx));
            session.read(cx).model.change_diff_request_id
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("inspector-change-diff-loading").is_some());
        assert!(matches!(
            emitted.borrow().last(),
            Some(InspectorEvent::SendCommand(
                UiCommand::PreviewChangeDiffWithId {
                    request_id,
                    from_turn: 2,
                    index: 1,
                }
            )) if *request_id == req_id
        ));

        // Receiving an error result clears loading and renders explicit error state.
        vcx.update(|_window, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ChangeDiffResult {
                        request_id: req_id,
                        path: "src/lib.rs".to_owned(),
                        result: Err("snapshot missing".to_owned()),
                    },
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("inspector-change-diff-loading").is_none());
        assert!(vcx.debug_bounds("inspector-change-diff-error").is_some());
    }
}
