//! Syntax-highlighted read-only File Preview tab hosted inside [`super::InspectorView`].
//!
//! Opened whenever the user clicks a file in the sidebar file manager, sharing the right
//! workbench's dynamic tab strip, expand toggle, unified `MedalTheme` chrome, and `syntect`
//! syntax highlighting engine.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, BorrowAppContext as _, ClipboardItem, Context, Div, ElementId, FontWeight, Image,
    InteractiveElement as _, IntoElement, ListHorizontalSizingBehavior, ObjectFit,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, StyledText, UniformListScrollHandle, div, font, img, px, uniform_list,
};

use crate::runtime::file_manager::{FilePreviewContent, FilePreviewData};
use crate::theme::MedalTheme;
use crate::ui::chat::message::detect_image_format_from_bytes;
use crate::ui::composer::format_byte_size;
use crate::ui::inspector::changes_tab::split_display_path;
use crate::ui::inspector::{InspectorEvent, InspectorView, icon_label_button};
use crate::ui::primitives::chrome::{COPY_FEEDBACK_DURATION, CopyFeedbackState};
use crate::ui::primitives::syntax::{HighlightedCodeLine, highlight_code_to_runs_cached};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, IconName, chrome, icons};
use crate::ui::sidebar_files::{icon_for_file_path, is_image_extension};

/// Fixed row height (logical pixels) for each syntax-highlighted source line in `uniform_list`.
const PREVIEW_LINE_HEIGHT: f32 = 19.0;

/// Per-tab state for an open read-only File Preview pane in [`InspectorView`].
pub(super) struct FilePreviewTabState {
    pub(super) path: PathBuf,
    pub(super) relative_path: String,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) data: Option<FilePreviewData>,
    pub(super) cached_image: Option<Arc<Image>>,
    /// Memoized `(is_dark, highlighted_lines, longest_line_index)` so renders never re-hash or
    /// re-highlight up to 512 KiB of source text on every frame.
    cached_highlighted: Option<(bool, Arc<[HighlightedCodeLine]>, usize)>,
    pub(super) load_gen: u64,
    pub(super) scroll_handle: UniformListScrollHandle,
}

impl FilePreviewTabState {
    pub(super) fn new(path: PathBuf, relative_path: String) -> Self {
        Self {
            path,
            relative_path,
            loading: true,
            error: None,
            data: None,
            cached_image: None,
            cached_highlighted: None,
            load_gen: 1,
            scroll_handle: UniformListScrollHandle::new(),
        }
    }

    /// Switch this preview tab to a different file, clearing old data and resetting scroll.
    pub(super) fn reset_for_path(&mut self, path: PathBuf, relative_path: String) -> u64 {
        self.path = path;
        self.relative_path = relative_path;
        self.loading = true;
        self.error = None;
        self.data = None;
        self.cached_image = None;
        self.cached_highlighted = None;
        self.load_gen = self.load_gen.wrapping_add(1).max(1);
        self.scroll_handle = UniformListScrollHandle::new();
        self.load_gen
    }

    /// Reload the currently open file in place without flashing `"Loading file…"` or losing the
    /// user's scroll position.
    pub(super) fn begin_reload_in_place(&mut self) -> u64 {
        if self.data.is_none() {
            self.loading = true;
        }
        self.error = None;
        self.load_gen = self.load_gen.wrapping_add(1).max(1);
        self.load_gen
    }

    pub(super) fn apply_loaded(&mut self, load_gen: u64, result: Result<FilePreviewData, String>) {
        if load_gen != self.load_gen {
            return;
        }
        self.loading = false;
        match result {
            Ok(mut data) => {
                // Skip state churn if an in-place reload read identical text/binary content.
                if self.data.as_ref() == Some(&data)
                    && !matches!(data.content, FilePreviewContent::Image { .. })
                {
                    self.error = None;
                    return;
                }
                self.relative_path.clone_from(&data.relative_path);
                self.cached_highlighted = None;
                self.cached_image = match &mut data.content {
                    FilePreviewContent::Image { bytes, .. } => {
                        // Move raw image bytes out of `data` into `gpui::Image` so we never
                        // retain duplicate 10 MiB buffers in memory.
                        let raw = std::mem::replace(bytes, Arc::new(Vec::new()));
                        let owned = Arc::try_unwrap(raw).unwrap_or_else(|arc| (*arc).clone());
                        detect_image_format_from_bytes(&owned)
                            .map(|fmt| Arc::new(Image::from_bytes(fmt, owned)))
                    }
                    FilePreviewContent::Text { .. } | FilePreviewContent::Binary { .. } => None,
                };
                self.data = Some(data);
                self.error = None;
            }
            Err(err) => {
                self.data = None;
                self.cached_image = None;
                self.cached_highlighted = None;
                self.error = Some(err);
            }
        }
    }

    /// Borrow the loaded text content without cloning (used lazily by the Copy button handler).
    pub(super) fn text_content(&self) -> Option<&str> {
        match &self.data.as_ref()?.content {
            FilePreviewContent::Text { content, .. } if !content.is_empty() => Some(content),
            _ => None,
        }
    }

    /// Ensure highlighted lines are memoized for `theme.is_dark` and return them with the index
    /// of the widest display line for horizontal scrolling measurement.
    pub(super) fn ensure_highlighted(
        &mut self,
        theme: &MedalTheme,
    ) -> Option<(Arc<[HighlightedCodeLine]>, usize)> {
        if let Some((cached_dark, lines, longest_ix)) = &self.cached_highlighted
            && *cached_dark == theme.is_dark
        {
            return Some((Arc::clone(lines), *longest_ix));
        }
        let FilePreviewContent::Text {
            content, language, ..
        } = &self.data.as_ref()?.content
        else {
            return None;
        };
        let lines = highlight_code_to_runs_cached(
            content,
            language.as_deref().unwrap_or(""),
            theme.is_dark,
            theme,
        );
        let longest_ix = lines
            .iter()
            .enumerate()
            .max_by_key(|(_, line)| line.text.chars().count())
            .map_or(0, |(ix, _)| ix);
        self.cached_highlighted = Some((theme.is_dark, Arc::clone(&lines), longest_ix));
        Some((lines, longest_ix))
    }

    #[cfg(test)]
    pub(super) const fn has_cached_highlight(&self) -> bool {
        self.cached_highlighted.is_some()
    }
}

/// Render the active File Preview tab inside [`InspectorView`].
pub(super) fn render_file_preview_tab(
    view: &mut InspectorView,
    pane_id: u64,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    // Populate memoized syntax highlights before borrowing state immutably for rendering.
    let highlighted_cache = view
        .file_preview_state_mut(pane_id)
        .and_then(|state| state.ensure_highlighted(theme));

    let Some(state) = view.file_preview_state(pane_id) else {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(chrome::empty_state(
                "No file selected",
                "Select a file in the sidebar to preview it.",
                theme,
            ))
            .into_any_element();
    };

    let header = render_preview_header(pane_id, state, theme, cx);
    let body = render_preview_body(pane_id, state, highlighted_cache, theme, cx);

    div()
        .id(("inspector-file-preview", pane_id))
        .debug_selector(|| "inspector-file-preview".into())
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(theme.bg_canvas)
        .child(header)
        .child(body)
        .into_any_element()
}

#[allow(clippy::too_many_lines)]
fn render_preview_header(
    pane_id: u64,
    state: &FilePreviewTabState,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let (dir_prefix, file_name) = split_display_path(Path::new(&state.relative_path));
    let file_icon = icon_for_file_path(&state.path);

    let mut path_row = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .overflow_hidden()
        .child(icons::icon_xs(file_icon, theme.text_secondary))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_baseline()
                .gap(px(4.0))
                .overflow_hidden()
                .child(
                    div()
                        .min_w_0()
                        .max_w(px(180.0))
                        .truncate()
                        .text_size(MedalTheme::text_sm())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_primary)
                        .whitespace_nowrap()
                        .child(SharedString::from(file_name)),
                )
                .children(dir_prefix.map(|prefix| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_muted)
                        .child(SharedString::from(prefix))
                })),
        );

    if let Some(data) = &state.data {
        path_row = path_row.child(chrome::badge(
            format_byte_size(data.size_bytes),
            BadgeTone::Neutral,
            theme,
        ));
        if let FilePreviewContent::Text { line_count, .. } = &data.content {
            path_row = path_row.child(chrome::badge(
                format!("{line_count} L"),
                BadgeTone::Neutral,
                theme,
            ));
        }
    }

    let ref_path = state.path.clone();
    let ref_rel = state.relative_path.clone();
    let is_image = state.data.as_ref().map_or_else(
        || is_image_extension(&state.path),
        |d| matches!(d.content, FilePreviewContent::Image { .. }),
    );
    let mention_btn = icon_label_button(
        ("inspector-file-mention", pane_id),
        if is_image {
            IconName::Paperclip
        } else {
            IconName::MessageSquare
        },
        if is_image { "Attach" } else { "@ Mention" },
        ButtonVariant::Secondary,
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(move |_this, _ev, _window, cx| {
        if is_image {
            cx.emit(InspectorEvent::AttachFile(ref_path.clone()));
        } else {
            cx.emit(InspectorEvent::ReferencePathInChat {
                path: ref_path.clone(),
                relative_path: ref_rel.clone(),
            });
        }
    }));

    // Include `load_gen` in copy button IDs so transient "Copied" feedback never bleeds across
    // different files opened in the reused File Preview tab.
    let copy_path_id = SharedString::from(format!(
        "inspector-file-copy-path-{pane_id}-{}",
        state.load_gen
    ));
    let copy_path_btn = chrome::copy_button_with_feedback(
        copy_path_id,
        "Path",
        state.relative_path.clone(),
        theme,
        cx,
    );

    let copy_content_btn = state
        .text_content()
        .is_some()
        .then(|| render_lazy_copy_content_button(pane_id, state.load_gen, theme, cx));

    let reveal_path = state.path.clone();
    let reveal_btn = chrome::svg_icon_button_sized(
        ("inspector-file-reveal", pane_id),
        IconName::ExternalLink,
        px(12.0),
        ButtonVariant::Ghost,
        theme,
    )
    .size(px(24.0))
    .on_click(cx.listener(move |_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::RevealInFileManager(reveal_path.clone()));
    }));

    let reload_btn = chrome::svg_icon_button_sized(
        ("inspector-file-reload", pane_id),
        IconName::RefreshCw,
        px(12.0),
        ButtonVariant::Ghost,
        theme,
    )
    .size(px(24.0))
    .on_click(cx.listener(move |this, _ev, _window, cx| {
        this.reload_file_preview_in_place(pane_id, cx);
    }));

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(MedalTheme::space_3())
        .py(px(8.0))
        .bg(theme.bg_sidebar)
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(path_row)
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(mention_btn)
                        .child(copy_path_btn)
                        .children(copy_content_btn),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .child(reveal_btn)
                        .child(reload_btn),
                ),
        )
}

/// Lazy copy button that reads file text from [`InspectorView`] only when clicked instead of
/// cloning up to 512 KiB of source text on every render frame.
fn render_lazy_copy_content_button(
    pane_id: u64,
    load_gen: u64,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> impl IntoElement + use<> {
    let element_id: ElementId =
        SharedString::from(format!("inspector-file-copy-content-{pane_id}-{load_gen}")).into();
    let is_copied = cx
        .try_global::<CopyFeedbackState>()
        .is_some_and(|state| state.is_copied(&element_id, Instant::now()));

    let (bg, border, text_color, hover_bg, hover_text, icon_name, label) = if is_copied {
        (
            theme.success_subtle,
            theme.success.opacity(0.40),
            theme.success,
            theme.success_subtle,
            theme.success,
            IconName::Check,
            "Copied",
        )
    } else {
        (
            theme.bg_elevated,
            theme.border_subtle,
            theme.text_secondary,
            theme.bg_surface_hover,
            theme.text_primary,
            IconName::Copy,
            "Copy",
        )
    };
    let active_bg = theme.bg_surface_active;
    let id_for_click = element_id.clone();

    div()
        .id(element_id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .px(px(7.0))
        .py(px(2.0))
        .rounded(MedalTheme::radius_sm())
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .text_color(text_color)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .on_click(cx.listener(move |this, _ev, window, cx| {
            let Some(payload) = this
                .file_preview_state(pane_id)
                .and_then(FilePreviewTabState::text_content)
                .map(str::to_owned)
            else {
                return;
            };
            cx.write_to_clipboard(ClipboardItem::new_string(payload));
            let stamped_at = Instant::now();
            cx.update_default_global::<CopyFeedbackState, _>(|state, _cx| {
                state.mark_copied_now(id_for_click.clone(), stamped_at);
            });
            window.refresh();

            let clear_id = id_for_click.clone();
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(COPY_FEEDBACK_DURATION).await;
                    let _ = cx.update(|window, cx| {
                        let cleared = cx.try_global::<CopyFeedbackState>().is_some()
                            && cx.update_global::<CopyFeedbackState, _>(|state, _cx| {
                                state.clear_if_stamped(&clear_id, stamped_at)
                            });
                        if cleared {
                            window.refresh();
                        }
                    });
                })
                .detach();
        }))
        .child(icons::icon_xs(icon_name, text_color))
        .child(label)
}

fn render_preview_body(
    pane_id: u64,
    state: &FilePreviewTabState,
    highlighted_cache: Option<(Arc<[HighlightedCodeLine]>, usize)>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    if state.loading {
        return div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(MedalTheme::text_sm())
            .text_color(theme.text_muted)
            .child("Loading file…")
            .into_any_element();
    }

    if let Some(err) = &state.error {
        return div()
            .flex_1()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(MedalTheme::space_2())
            .px(MedalTheme::space_4())
            .child(icons::icon_md(IconName::AlertTriangle, theme.danger))
            .child(
                div()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_primary)
                    .child("Could not load file"),
            )
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child(SharedString::from(err.clone())),
            )
            .child(
                chrome::button(
                    ("inspector-file-retry", pane_id),
                    "Retry",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.reload_file_preview(pane_id, cx);
                })),
            )
            .into_any_element();
    }

    let Some(data) = &state.data else {
        return div().flex_1().into_any_element();
    };

    match &data.content {
        FilePreviewContent::Text {
            line_count,
            truncated_bytes,
            truncated_lines,
            ..
        } => render_text_preview(
            pane_id,
            state,
            highlighted_cache,
            *line_count,
            data.size_bytes,
            *truncated_bytes,
            *truncated_lines,
            theme,
            cx,
        ),
        FilePreviewContent::Image { media_type, .. } => {
            render_image_preview(pane_id, state, media_type, data.size_bytes, theme)
        }
        FilePreviewContent::Binary { reason } => {
            render_binary_preview(pane_id, &state.path, reason, data.size_bytes, theme, cx)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_text_preview(
    pane_id: u64,
    state: &FilePreviewTabState,
    highlighted_cache: Option<(Arc<[HighlightedCodeLine]>, usize)>,
    line_count: usize,
    size_bytes: u64,
    truncated_bytes: bool,
    truncated_lines: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    if size_bytes == 0 {
        return div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(chrome::empty_state(
                "Empty file",
                "This file has no content yet.",
                theme,
            ))
            .into_any_element();
    }

    let (lines_arc, longest_line_ix) = highlighted_cache.unwrap_or_else(|| {
        let blank = vec![HighlightedCodeLine {
            text: String::new(),
            highlights: Vec::new(),
        }];
        (Arc::from(blank), 0)
    });
    let total_lines = lines_arc.len().max(line_count).max(1);
    let gutter_digits = total_lines.to_string().len().max(3);
    let gutter_width = px(f32::from(u16::try_from(gutter_digits).unwrap_or(4)) * 8.0 + 16.0);
    let truncation_banner = (truncated_bytes || truncated_lines).then(|| {
        let reason = if truncated_lines {
            format!("Showing first {line_count} lines.")
        } else {
            format!(
                "Preview truncated ({} total).",
                format_byte_size(size_bytes)
            )
        };
        div()
            .w_full()
            .flex_shrink_0()
            .px(MedalTheme::space_3())
            .py(px(5.0))
            .bg(theme.bg_sidebar)
            .border_t_1()
            .border_color(theme.border_subtle)
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(SharedString::from(reason))
    });

    let scroll_handle = state.scroll_handle.clone();
    let list = uniform_list(
        ("inspector-file-code-lines", pane_id),
        total_lines,
        cx.processor(move |_this, range: Range<usize>, _window, cx| {
            let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
            let mono_font = font(MedalTheme::mono_font());
            let empty_line = HighlightedCodeLine {
                text: String::new(),
                highlights: Vec::new(),
            };
            let mut out = Vec::with_capacity(range.len());
            for ix in range {
                let line = lines_arc.get(ix).unwrap_or(&empty_line);
                out.push(render_code_line(
                    ix + 1,
                    line,
                    gutter_width,
                    &mono_font,
                    &theme,
                ));
            }
            out
        }),
    )
    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
    .with_width_from_item(Some(longest_line_ix.min(total_lines.saturating_sub(1))))
    .track_scroll(scroll_handle)
    .flex_1()
    .min_h_0()
    .w_full()
    .bg(theme.bg_code)
    .py(px(6.0));

    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(list)
        .children(truncation_banner)
        .into_any_element()
}

fn render_image_preview(
    pane_id: u64,
    state: &FilePreviewTabState,
    media_type: &str,
    size_bytes: u64,
    theme: &MedalTheme,
) -> AnyElement {
    let preview_el: AnyElement = if let Some(image_data) = &state.cached_image {
        img(Arc::clone(image_data))
            .id(("inspector-file-image", pane_id))
            .max_w_full()
            .max_h_full()
            .object_fit(ObjectFit::Contain)
            .rounded(MedalTheme::radius_md())
            .into_any_element()
    } else {
        icons::icon_md(IconName::Image, theme.text_muted).into_any_element()
    };

    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .bg(theme.bg_code)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(MedalTheme::space_3())
        .p(MedalTheme::space_4())
        .overflow_hidden()
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_center()
                .child(preview_el),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "{media_type} · {}",
                    format_byte_size(size_bytes)
                ))),
        )
        .into_any_element()
}

fn render_binary_preview(
    pane_id: u64,
    path: &Path,
    reason: &str,
    size_bytes: u64,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    let reveal_path = path.to_path_buf();
    let reveal_label = if cfg!(target_os = "macos") {
        "Reveal in Finder"
    } else {
        "Show in File Manager"
    };
    div()
        .flex_1()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_4())
        .child(icons::icon_md(IconName::File, theme.text_muted))
        .child(
            div()
                .text_size(MedalTheme::text_md())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .child("Binary file"),
        )
        .child(
            div()
                .text_size(MedalTheme::text_sm())
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "{reason} ({})",
                    format_byte_size(size_bytes)
                ))),
        )
        .child(
            icon_label_button(
                ("inspector-binary-reveal", pane_id),
                IconName::ExternalLink,
                reveal_label,
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |_this, _ev, _window, cx| {
                cx.emit(InspectorEvent::RevealInFileManager(reveal_path.clone()));
            })),
        )
        .into_any_element()
}

fn render_code_line(
    line_no: usize,
    line: &HighlightedCodeLine,
    gutter_width: gpui::Pixels,
    mono_font: &gpui::Font,
    theme: &MedalTheme,
) -> AnyElement {
    let body: AnyElement = if line.text.is_empty() {
        div().child(" ").into_any_element()
    } else {
        let runs = line.to_text_runs(mono_font, theme.text_primary);
        StyledText::new(SharedString::from(line.text.clone()))
            .with_runs(runs)
            .into_any_element()
    };

    div()
        .w_full()
        .h(px(PREVIEW_LINE_HEIGHT))
        .flex()
        .items_center()
        .font_family(MedalTheme::mono_font())
        .text_size(px(12.0))
        .child(
            div()
                .w(gutter_width)
                .flex_shrink_0()
                .pr(px(10.0))
                .text_right()
                .text_color(theme.text_muted.opacity(0.6))
                .whitespace_nowrap()
                .child(line_no.to_string()),
        )
        .child(
            div()
                .flex_shrink_0()
                .pr(MedalTheme::space_4())
                .whitespace_nowrap()
                .child(body),
        )
        .into_any_element()
}
