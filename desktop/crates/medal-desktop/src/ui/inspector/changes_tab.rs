//! Changes & Diff inspector tab displaying tracked workspace edits, restore actions, and a
//! live unified diff preview pane.

use std::path::Path;

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use medal_protocol::PolicyMode;

use crate::runtime::protocol::{ChangeRowView, ChangeStatusView, ChangesSummaryView, UiCommand};
use crate::state::types::ConfirmAction;
use crate::theme::MedalTheme;
use crate::ui::inspector::{InspectorEvent, InspectorView, disabled_button};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, chrome, render_unified_diff};

/// Maximum diff lines displayed inside the inspector unified diff pane.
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

/// Render the Changes & Diff inspector tab for [`InspectorView`].
pub(super) fn render_changes_tab(
    view: &InspectorView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let (changes, from_turn, selected_index, loaded_diff, is_read_only, is_busy) = {
        let vm = view.session().read(cx);
        (
            vm.model.changes.clone(),
            vm.model.changes_from_turn.max(1),
            vm.selected_change_index,
            vm.model.loaded_change_diff.clone(),
            vm.model.policy_mode == PolicyMode::Plan,
            vm.model.is_busy,
        )
    };

    let counts = ChangesCounts::from_summary(&changes);
    let confirming_forget = view.is_confirming_forget_restore();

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
        changes.missing_snapshots,
        is_read_only,
        is_busy,
        theme,
        cx,
    ));

    if changes.rows.is_empty() {
        return root
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(chrome::empty_state(
                        "No tracked changes",
                        "Files edited by Medal in this session appear here with instant diff preview and one-click restore.",
                        theme,
                    )),
            )
            .into_any_element();
    }

    let mut rows_list = div()
        .id("inspector-changes-list")
        .w_full()
        .max_h(px(260.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(MedalTheme::space_2());

    for row in &changes.rows {
        let is_selected = selected_index == Some(row.index);
        rows_list = rows_list.child(render_change_row(
            row,
            from_turn,
            is_selected,
            is_read_only,
            is_busy,
            theme,
            cx,
        ));
    }

    let selected_row_path = selected_index.and_then(|idx| {
        changes
            .rows
            .iter()
            .find(|r| r.index == idx)
            .map(|r| r.path.display().to_string())
    });

    root.child(rows_list)
        .child(chrome::divider(theme))
        .child(render_diff_pane(
            loaded_diff.as_ref(),
            selected_row_path.as_deref(),
            theme,
        ))
        .into_any_element()
}

fn render_pending_restore_banner(
    confirming: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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
        "Confirm abandoning the interrupted restore checkpoint? Completed writes stay on disk."
    } else {
        "A previous file restore was interrupted midway. Forget the checkpoint to clear recovery state without reverting completed writes."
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
                        .child(chrome::status_dot(BadgeTone::Warning, theme))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.warning)
                                .child("Interrupted Restore Pending"),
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

fn render_summary_header(
    counts: ChangesCounts,
    from_turn: usize,
    missing_snapshots: usize,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let refresh_btn = chrome::icon_button(
        "inspector-changes-refresh",
        "↻",
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshChanges {
            from_turn: 1,
        }));
    }));

    let mut right_controls = div().flex().items_center().gap(px(4.0)).child(refresh_btn);

    if counts.ready > 0 {
        if is_read_only || is_busy {
            right_controls =
                right_controls.child(disabled_button("Restore All", ButtonSize::Sm, theme));
        } else {
            let ready_count = counts.ready;
            right_controls = right_controls.child(
                chrome::button(
                    "inspector-changes-restore-all",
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
        .gap(px(4.0))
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

    if missing_snapshots > 0 || counts.conflict > 0 {
        let mut sub_notes = Vec::new();
        if counts.conflict > 0 {
            sub_notes.push(format!("{} conflict(s)", counts.conflict));
        }
        if missing_snapshots > 0 {
            sub_notes.push(format!("{missing_snapshots} missing snapshot(s)"));
        }
        header = header.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(sub_notes.join(" · "))),
        );
    }

    header
}

fn render_change_row(
    row: &ChangeRowView,
    from_turn: usize,
    is_selected: bool,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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
            this.session()
                .update(cx, |vm, cx| vm.set_selected_change(Some(row_index), cx));
            cx.emit(InspectorEvent::SendCommand(UiCommand::PreviewChangeDiff {
                from_turn,
                index: row_index,
            }));
        }))
        .child(render_change_path_line(row, theme))
        .child(render_change_meta_strip(row, theme));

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
                .items_baseline()
                .gap(px(2.0))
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
                            .overflow_hidden()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .whitespace_nowrap()
                            .child(SharedString::from(prefix)),
                    )
                }),
        )
        .child(chrome::badge(status_label, status_tone, theme))
}

fn render_change_meta_strip(row: &ChangeRowView, theme: &MedalTheme) -> Div {
    let mut meta_strip = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child(SharedString::from(format_edit_meta(row)));

    if row.is_created {
        meta_strip = meta_strip.child(chrome::badge("new", BadgeTone::Accent, theme));
    }
    if row.interrupted {
        meta_strip = meta_strip.child(chrome::badge("external edit", BadgeTone::Warning, theme));
    }
    meta_strip
}

fn render_single_restore_button(
    row: &ChangeRowView,
    from_turn: usize,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    if is_read_only || is_busy {
        return disabled_button("Restore", ButtonSize::Sm, theme).into_any_element();
    }
    let row_index = row.index;
    let restore_path = row.path.display().to_string();
    chrome::button(
        ("inspector-change-restore", row_index),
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
    loaded_diff: Option<&(String, String)>,
    selected_row_path: Option<&str>,
    theme: &MedalTheme,
) -> Div {
    let title = loaded_diff
        .map(|(path, _)| path.as_str())
        .or(selected_row_path)
        .unwrap_or("Diff Preview");

    let header = div()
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
                .overflow_hidden()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .whitespace_nowrap()
                .child(SharedString::from(title.to_owned())),
        )
        .child(chrome::badge("Diff", BadgeTone::Neutral, theme));

    let body: AnyElement = match loaded_diff {
        Some((_, diff_text)) if !diff_text.trim().is_empty() => div()
            .id("inspector-diff-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p(MedalTheme::space_2())
            .child(render_unified_diff(
                "inspector-diff",
                diff_text,
                Some(INSPECTOR_DIFF_MAX_LINES),
                theme,
            ))
            .into_any_element(),
        Some(_) => div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(chrome::empty_state(
                "No diff content",
                "This file snapshot has no textual diff lines to preview.",
                theme,
            ))
            .into_any_element(),
        None if selected_row_path.is_some() => div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(chrome::empty_state(
                "Loading diff…",
                "Fetching unified diff preview from workspace snapshots.",
                theme,
            ))
            .into_any_element(),
        None => div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(chrome::empty_state(
                "Select a file to inspect",
                "Click any modified file above to view its unified diff.",
                theme,
            ))
            .into_any_element(),
    };

    div()
        .flex_1()
        .min_h(px(160.0))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header)
        .child(body)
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
    use std::path::PathBuf;

    use super::*;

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
}
