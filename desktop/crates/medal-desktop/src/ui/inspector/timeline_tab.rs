//! Timeline / Rewind inspector tab displaying chronological active-branch user turn checkpoints
//! with non-destructive chat rewind/fork and confirmed file-restoring rewind actions.

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use medal_core::RewindPoint;
use medal_protocol::{EntryId, PolicyMode};

use crate::runtime::protocol::UiCommand;
use crate::state::types::ConfirmAction;
use crate::theme::MedalTheme;
use crate::ui::inspector::{InspectorEvent, InspectorView, disabled_button};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, chrome};

/// Default character cap for truncated turn prompt previews inside timeline cards.
pub const TIMELINE_PREVIEW_MAX_CHARS: usize = 120;

/// Format an [`EntryId`] into an 8-character short prefix for compact timeline badges.
pub fn short_entry_id(entry_id: EntryId) -> String {
    let full = entry_id.to_string();
    full.chars().take(8).collect()
}

/// Collapse whitespace and safely truncate a prompt preview to at most `max_chars` Unicode scalar
/// values, appending an ellipsis (`…`) when truncated.
pub fn truncate_prompt_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "(empty prompt)".to_owned();
    }
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        return collapsed;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = collapsed.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Render the Timeline / Rewind inspector tab for [`InspectorView`].
pub(super) fn render_timeline_tab(
    view: &InspectorView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let (points, head_entry_id, git_branch, is_read_only, is_busy) = {
        let vm = view.session().read(cx);
        (
            vm.model.rewind_points.clone(),
            vm.model.head_entry_id,
            vm.model.git_branch.clone(),
            vm.model.policy_mode == PolicyMode::Plan,
            vm.model.is_busy,
        )
    };

    let mut root =
        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(render_timeline_header(
                head_entry_id,
                git_branch.as_deref(),
                points.len(),
                theme,
                cx,
            ));

    if is_read_only {
        root = root.child(
            div()
                .w_full()
                .flex_shrink_0()
                .px(MedalTheme::space_3())
                .pt(MedalTheme::space_2())
                .child(
                    div()
                        .w_full()
                        .px(MedalTheme::space_2())
                        .py(px(6.0))
                        .rounded(MedalTheme::radius_md())
                        .bg(theme.warning_subtle)
                        .border_1()
                        .border_color(theme.warning.opacity(0.4))
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.warning)
                        .child("Plan mode (read-only): chat rewind is available, but file restoration is disabled."),
                ),
        );
    }

    if points.is_empty() {
        return root
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(chrome::empty_state(
                        "No rewind points yet",
                        "Each user turn creates a non-destructive checkpoint on the active branch.",
                        theme,
                    )),
            )
            .into_any_element();
    }

    let last_idx = points.len().saturating_sub(1);
    let mut list = div()
        .id("inspector-timeline-list")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .p(MedalTheme::space_3());

    for (idx, point) in points.iter().enumerate() {
        let is_latest = idx == last_idx;
        list = list.child(render_turn_card(
            point,
            is_latest,
            is_read_only,
            is_busy,
            theme,
            cx,
        ));
    }

    root.child(list).into_any_element()
}

fn render_timeline_header(
    head_entry_id: Option<EntryId>,
    git_branch: Option<&str>,
    point_count: usize,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let head_label = match head_entry_id {
        Some(id) => format!("HEAD · {}", short_entry_id(id)),
        None => "HEAD · empty".to_owned(),
    };

    let refresh_btn = chrome::icon_button(
        "inspector-timeline-refresh",
        "↻",
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshRewindPoints));
    }));

    let mut badges = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(chrome::pill(head_label, BadgeTone::Accent, theme));

    if let Some(branch) = git_branch.filter(|b| !b.trim().is_empty()) {
        badges = badges.child(chrome::badge(
            format!("⎇ {branch}"),
            BadgeTone::Neutral,
            theme,
        ));
    }

    let count_text = if point_count == 1 {
        "1 turn".to_owned()
    } else {
        format!("{point_count} turns")
    };

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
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
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child("BRANCH TIMELINE"),
                        )
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .text_color(theme.text_muted)
                                .child(SharedString::from(format!("· {count_text}"))),
                        ),
                )
                .child(refresh_btn),
        )
        .child(badges)
}

fn render_turn_card(
    point: &RewindPoint,
    is_latest: bool,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let preview_source = if point.preview.trim().is_empty() {
        point.raw_input.as_str()
    } else {
        point.preview.as_str()
    };
    let preview_text = truncate_prompt_preview(preview_source, TIMELINE_PREVIEW_MAX_CHARS);

    let mut card = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(if is_latest {
            theme.accent_border
        } else {
            theme.border_subtle
        })
        .child(render_turn_card_header(point, is_latest, theme))
        .child(
            div()
                .w_full()
                .text_size(MedalTheme::text_sm())
                .text_color(theme.text_primary)
                .child(SharedString::from(preview_text)),
        )
        .child(render_turn_card_actions(
            point,
            is_read_only,
            is_busy,
            theme,
            cx,
        ));

    if is_read_only {
        card = card.child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .child("File restore disabled in Plan mode."),
        );
    } else if point.parent_entry_id.is_none() {
        card = card.child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .child("Session root checkpoint cannot be rewound further."),
        );
    }

    card
}

fn render_turn_card_header(point: &RewindPoint, is_latest: bool, theme: &MedalTheme) -> Div {
    let turn_badge_tone = if is_latest {
        BadgeTone::Accent
    } else {
        BadgeTone::Neutral
    };
    let dot_tone = if is_latest {
        BadgeTone::Accent
    } else {
        BadgeTone::Info
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(chrome::status_dot(dot_tone, theme))
                .child(chrome::badge(
                    format!("Turn #{}", point.turn_index),
                    turn_badge_tone,
                    theme,
                )),
        )
        .child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(short_entry_id(point.user_entry_id))),
        )
}

fn render_turn_card_actions(
    point: &RewindPoint,
    is_read_only: bool,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let can_rewind = !is_busy && point.parent_entry_id.is_some();
    let can_restore_files = can_rewind && !is_read_only;

    let chat_btn: AnyElement = if can_rewind {
        let point_for_chat = point.clone();
        chrome::button(
            ("inspector-rewind-chat", point.turn_index),
            "Fork / Rewind Chat",
            ButtonVariant::Secondary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(move |_this, _ev, _window, cx| {
            cx.emit(InspectorEvent::SendCommand(UiCommand::Rewind {
                point: point_for_chat.clone(),
                restore_files: false,
            }));
        }))
        .into_any_element()
    } else {
        disabled_button("Fork / Rewind Chat", ButtonSize::Sm, theme).into_any_element()
    };

    let files_btn: AnyElement = if can_restore_files {
        let point_for_files = point.clone();
        chrome::button(
            ("inspector-rewind-files", point.turn_index),
            "Restore Files + Chat",
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(move |_this, _ev, _window, cx| {
            cx.emit(InspectorEvent::RequestConfirm(
                ConfirmAction::RewindWithRestore {
                    point: point_for_files.clone(),
                },
            ));
        }))
        .into_any_element()
    } else {
        disabled_button("Restore Files + Chat", ButtonSize::Sm, theme).into_any_element()
    };

    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(chat_btn)
        .child(files_btn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_entry_id_takes_eight_chars() {
        let id = EntryId::new();
        let prefix = short_entry_id(id);
        assert_eq!(prefix.chars().count(), 8);
        assert!(id.to_string().starts_with(&prefix));
    }

    #[test]
    fn truncate_prompt_preview_collapses_whitespace_and_handles_unicode() {
        assert_eq!(truncate_prompt_preview("   \n\t  ", 20), "(empty prompt)");
        assert_eq!(
            truncate_prompt_preview("  fix   build\nnow  ", 40),
            "fix build now"
        );
        assert_eq!(truncate_prompt_preview("abcdefghij", 6), "abcde…");
        assert_eq!(truncate_prompt_preview("你好世界测试文本", 5), "你好世界…");
        assert_eq!(truncate_prompt_preview("hello", 1), "…");
        assert_eq!(truncate_prompt_preview("hello", 0), "");
    }
}
