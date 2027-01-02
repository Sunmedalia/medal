//! Syntax-highlighted read-only File Preview tab hosted inside [`super::InspectorView`].
//!
//! Opened whenever the user clicks a file in the sidebar file manager, sharing the right
//! workbench's dynamic tab strip, expand toggle, unified `MedalTheme` chrome, and `syntect`
//! syntax highlighting engine.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Div, FontWeight, Image, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, StyledText, UniformListScrollHandle, div, font, img, px, uniform_list,
};

use crate::runtime::file_manager::{FilePreviewContent, FilePreviewData};
use crate::theme::MedalTheme;
use crate::ui::chat::message::detect_image_format_from_bytes;
use crate::ui::composer::format_byte_size;
use crate::ui::inspector::changes_tab::split_display_path;
use crate::ui::inspector::{InspectorEvent, InspectorView, icon_label_button};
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
            load_gen: 1,
            scroll_handle: UniformListScrollHandle::new(),
        }
    }

    pub(super) fn reset_for_path(&mut self, path: PathBuf, relative_path: String) -> u64 {
        self.path = path;
        self.relative_path = relative_path;
        self.loading = true;
        self.error = None;
        self.data = None;
        self.cached_image = None;
        self.load_gen = self.load_gen.wrapping_add(1).max(1);
        self.scroll_handle = UniformListScrollHandle::new();
        self.load_gen
    }

    pub(super) fn apply_loaded(&mut self, load_gen: u64, result: Result<FilePreviewData, String>) {
        if load_gen != self.load_gen {
            return;
        }
        self.loading = false;
        match result {
            Ok(data) => {
                self.relative_path.clone_from(&data.relative_path);
                self.cached_image = match &data.content {
                    FilePreviewContent::Image { bytes, .. } => {
                        detect_image_format_from_bytes(bytes)
                            .map(|fmt| Arc::new(Image::from_bytes(fmt, bytes.as_ref().clone())))
                    }
                    FilePreviewContent::Text { .. } | FilePreviewContent::Binary { .. } => None,
                };
                self.data = Some(data);
                self.error = None;
            }
            Err(err) => {
                self.data = None;
                self.cached_image = None;
                self.error = Some(err);
            }
        }
    }
}

/// Render the active File Preview tab inside [`InspectorView`].
pub(super) fn render_file_preview_tab(
    view: &InspectorView,
    pane_id: u64,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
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
    let body = render_preview_body(pane_id, state, theme, cx);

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
                        .flex_shrink_0()
                        .text_size(MedalTheme::text_sm())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_primary)
                        .whitespace_nowrap()
                        .child(SharedString::from(file_name)),
                )
                .children(dir_prefix.map(|prefix| {
                    div()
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
    let is_image = is_image_extension(&state.path);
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

    let copy_path_btn = chrome::copy_button_with_feedback(
        ("inspector-file-copy-path", pane_id),
        "Path",
        state.relative_path.clone(),
        theme,
        cx,
    );

    let copy_content_btn = state.data.as_ref().and_then(|data| match &data.content {
        FilePreviewContent::Text { content, .. } if !content.is_empty() => {
            Some(chrome::copy_button_with_feedback(
                ("inspector-file-copy-content", pane_id),
                "Copy",
                content.clone(),
                theme,
                cx,
            ))
        }
        _ => None,
    });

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
        this.reload_file_preview(pane_id, cx);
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

fn render_preview_body(
    pane_id: u64,
    state: &FilePreviewTabState,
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
            content,
            language,
            line_count,
            truncated_bytes,
            truncated_lines,
        } => render_text_preview(
            pane_id,
            state,
            content,
            language.as_deref(),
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
    content: &str,
    language: Option<&str>,
    line_count: usize,
    size_bytes: u64,
    truncated_bytes: bool,
    truncated_lines: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    if content.is_empty() {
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

    let highlighted =
        highlight_code_to_runs_cached(content, language.unwrap_or(""), theme.is_dark, theme);
    let total_lines = highlighted.len();
    let gutter_digits = total_lines.max(1).to_string().len().max(3);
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

    let lines_arc = Arc::clone(&highlighted);
    let scroll_handle = state.scroll_handle.clone();
    let list = uniform_list(
        ("inspector-file-code-lines", pane_id),
        total_lines,
        cx.processor(move |_this, range: Range<usize>, _window, cx| {
            let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
            let mono_font = font(MedalTheme::mono_font());
            let mut out = Vec::with_capacity(range.len());
            for ix in range {
                if let Some(line) = lines_arc.get(ix) {
                    out.push(render_code_line(
                        ix + 1,
                        line,
                        gutter_width,
                        &mono_font,
                        &theme,
                    ));
                }
            }
            out
        }),
    )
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
            .max_w(px(520.0))
            .max_h(px(420.0))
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
        .child(preview_el)
        .child(
            div()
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
                "Reveal in Finder",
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
                .flex_1()
                .min_w_0()
                .pr(MedalTheme::space_3())
                .overflow_hidden()
                .whitespace_nowrap()
                .child(body),
        )
        .into_any_element()
}
