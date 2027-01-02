//! Sleek multiline chat composer with macOS CJK IME preservation, `@path` autocomplete,
//! clipboard image paste, and Finder drag-and-drop attachment staging.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable,
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use medal_protocol::PolicyMode;
use medal_tools::multimodal::{
    MAX_IMAGE_BYTES, MAX_IPYNB_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime,
};

use crate::runtime::protocol::{AttachmentDraft, ClipboardImageData, UiCommand};
use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::SessionViewModel;
use crate::theme::MedalTheme;
use crate::ui::at_popup::{AtMentionSelection, AtPopupEvent, AtPopupView, detect_at_mention};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, TextEditorMode, chrome,
};

const COMPOSER_MIN_ROWS: usize = 2;
const COMPOSER_MAX_ROWS: usize = 10;
const MAX_WORKSPACE_FILE_DROP_BYTES: usize = 10 * 1024 * 1024;
const SNIFF_BYTES_LEN: usize = 512;

/// Events emitted by [`ComposerView`] for the workbench shell to handle.
#[derive(Debug, Clone)]
pub enum ComposerEvent {
    /// Dispatch a [`UiCommand`] (`Prompt`, `Steer`, or `Cancel`) to the active session bridge.
    SendCommand(UiCommand),
    /// Open the native file picker to attach one or more files to the active session.
    OpenAttachPicker,
    /// Surface a local attachment validation warning or status notice.
    Notice {
        /// Human-readable message text.
        text: String,
        /// Whether this notice represents an error condition.
        is_error: bool,
    },
}

/// Classification of a file or directory dropped onto or attached to the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DroppedAttachmentKind {
    /// Supported image file (`PNG`, `JPEG`, `GIF`, `WebP`) verified by file signature.
    ImageFile,
    /// PDF document verified by `%PDF-` header and inline size budget.
    PdfFile,
    /// Jupyter Notebook (`.ipynb`) within size cap.
    NotebookFile,
    /// UTF-8 workspace source or text file.
    WorkspaceFile,
    /// Directory attached as a bounded listing.
    Directory,
}

/// Result of validating and classifying a dropped or picked filesystem path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedAttachment {
    /// Semantic file classification.
    pub kind: DroppedAttachmentKind,
    /// Frozen protocol [`AttachmentDraft`] ready to stage into [`SessionViewModel`].
    pub draft: AttachmentDraft,
}

/// Validate a pasted clipboard image against `medal_tools::multimodal` size and magic-byte rules.
pub fn validate_clipboard_image(mut img: ClipboardImageData) -> Result<ClipboardImageData, String> {
    if img.bytes.is_empty() {
        return Err("Clipboard image is empty.".to_owned());
    }
    if img.bytes.len() > MAX_IMAGE_BYTES {
        let max_mib = MAX_IMAGE_BYTES / (1024 * 1024);
        return Err(format!(
            "Clipboard image '{}' ({}) exceeds the {max_mib} MiB limit.",
            img.suggested_name,
            format_byte_size(u64::try_from(img.bytes.len()).unwrap_or(u64::MAX))
        ));
    }
    let Some(detected_mime) = detect_image_mime(&img.bytes) else {
        return Err(format!(
            "Unsupported clipboard image '{}' (expected PNG, JPEG, GIF, or WebP).",
            img.suggested_name
        ));
    };
    img.media_type = detected_mime.to_owned();
    Ok(img)
}

/// Validate and classify a dropped or picked filesystem path into an [`AttachmentDraft`].
pub fn classify_attachment_path(
    path: &Path,
    workspace_root: &Path,
) -> Result<ClassifiedAttachment, String> {
    let display_base = compute_display_name(path, workspace_root);
    let meta =
        std::fs::metadata(path).map_err(|err| format!("Cannot read '{display_base}': {err}"))?;

    if meta.is_dir() {
        let display_name = if display_base.ends_with('/') {
            display_base
        } else {
            format!("{display_base}/")
        };
        return Ok(ClassifiedAttachment {
            kind: DroppedAttachmentKind::Directory,
            draft: AttachmentDraft::File {
                path: path.to_path_buf(),
                display_name,
                byte_len: None,
                mime_type: Some("inode/directory".to_owned()),
            },
        });
    }

    if !meta.is_file() {
        return Err(format!("Skipped non-regular file '{display_base}'."));
    }

    let byte_len = meta.len();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => {
            classify_image_file(path, display_base, byte_len)
        }
        Some("pdf") => classify_pdf_file(path, display_base, byte_len),
        Some("ipynb") => classify_notebook_file(path, display_base, byte_len),
        _ => classify_untyped_file(path, display_base, byte_len),
    }
}

fn classify_image_file(
    path: &Path,
    display_name: String,
    byte_len: u64,
) -> Result<ClassifiedAttachment, String> {
    let len_usize = usize::try_from(byte_len).unwrap_or(usize::MAX);
    if len_usize > MAX_IMAGE_BYTES {
        let max_mib = MAX_IMAGE_BYTES / (1024 * 1024);
        return Err(format!(
            "Image '{display_name}' ({}) exceeds the {max_mib} MiB limit.",
            format_byte_size(byte_len)
        ));
    }
    let header = read_file_prefix(path, 32, &display_name)?;
    let Some(mime) = detect_image_mime(&header) else {
        return Err(format!(
            "'{display_name}' is not a valid PNG, JPEG, GIF, or WebP image."
        ));
    };
    Ok(ClassifiedAttachment {
        kind: DroppedAttachmentKind::ImageFile,
        draft: AttachmentDraft::File {
            path: path.to_path_buf(),
            display_name,
            byte_len: Some(byte_len),
            mime_type: Some(mime.to_owned()),
        },
    })
}

fn classify_pdf_file(
    path: &Path,
    display_name: String,
    byte_len: u64,
) -> Result<ClassifiedAttachment, String> {
    let len_usize = usize::try_from(byte_len).unwrap_or(usize::MAX);
    if len_usize > MAX_PDF_INLINE_BYTES {
        let max_mib = MAX_PDF_INLINE_BYTES / (1024 * 1024);
        return Err(format!(
            "PDF '{display_name}' ({}) exceeds the {max_mib} MiB attachment limit.",
            format_byte_size(byte_len)
        ));
    }
    let header = read_file_prefix(path, 16, &display_name)?;
    if !header.starts_with(b"%PDF-") {
        return Err(format!(
            "'{display_name}' does not have a valid %PDF- header."
        ));
    }
    Ok(ClassifiedAttachment {
        kind: DroppedAttachmentKind::PdfFile,
        draft: AttachmentDraft::File {
            path: path.to_path_buf(),
            display_name,
            byte_len: Some(byte_len),
            mime_type: Some("application/pdf".to_owned()),
        },
    })
}

fn classify_notebook_file(
    path: &Path,
    display_name: String,
    byte_len: u64,
) -> Result<ClassifiedAttachment, String> {
    let len_usize = usize::try_from(byte_len).unwrap_or(usize::MAX);
    if len_usize > MAX_IPYNB_BYTES {
        let max_mib = MAX_IPYNB_BYTES / (1024 * 1024);
        return Err(format!(
            "Notebook '{display_name}' ({}) exceeds the {max_mib} MiB limit.",
            format_byte_size(byte_len)
        ));
    }
    Ok(ClassifiedAttachment {
        kind: DroppedAttachmentKind::NotebookFile,
        draft: AttachmentDraft::File {
            path: path.to_path_buf(),
            display_name,
            byte_len: Some(byte_len),
            mime_type: Some("application/x-ipynb+json".to_owned()),
        },
    })
}

fn classify_untyped_file(
    path: &Path,
    display_name: String,
    byte_len: u64,
) -> Result<ClassifiedAttachment, String> {
    let len_usize = usize::try_from(byte_len).unwrap_or(usize::MAX);
    let prefix = read_file_prefix(path, SNIFF_BYTES_LEN, &display_name)?;
    if detect_image_mime(&prefix).is_some() {
        return classify_image_file(path, display_name, byte_len);
    }
    if prefix.starts_with(b"%PDF-") {
        return classify_pdf_file(path, display_name, byte_len);
    }
    if len_usize > MAX_WORKSPACE_FILE_DROP_BYTES {
        let max_mib = MAX_WORKSPACE_FILE_DROP_BYTES / (1024 * 1024);
        return Err(format!(
            "File '{display_name}' ({}) exceeds the {max_mib} MiB attachment limit.",
            format_byte_size(byte_len)
        ));
    }
    if prefix.contains(&0) {
        return Err(format!("Skipped unsupported binary file '{display_name}'."));
    }
    Ok(ClassifiedAttachment {
        kind: DroppedAttachmentKind::WorkspaceFile,
        draft: AttachmentDraft::File {
            path: path.to_path_buf(),
            display_name,
            byte_len: Some(byte_len),
            mime_type: infer_text_mime(path),
        },
    })
}

/// Map a [`PolicyMode`] to its composer pill label and semantic [`BadgeTone`].
pub const fn policy_mode_badge(mode: PolicyMode) -> (&'static str, BadgeTone) {
    match mode {
        PolicyMode::Standard => ("Standard", BadgeTone::Neutral),
        PolicyMode::Plan => ("Plan · Read-Only", BadgeTone::Info),
        PolicyMode::AutoEdit => ("Auto-Edit", BadgeTone::Accent),
        PolicyMode::BypassApprovals => ("Auto", BadgeTone::Warning),
        PolicyMode::Yolo => ("YOLO", BadgeTone::Danger),
        _ => ("Custom", BadgeTone::Neutral),
    }
}

/// Format a byte length into a concise human-readable label (e.g. `"512 B"`, `"14 KB"`, `"1.5 MB"`).
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;

    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        let kb = bytes.div_ceil(KIB);
        format!("{kb} KB")
    } else {
        let tenths = bytes.saturating_mul(10) / MIB;
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}

/// Multiline composer card with embedded [`TextEditor`], `@path` popup, staged attachments strip,
/// drag-and-drop, and Send / Steer / Stop controls.
pub struct ComposerView {
    session: Entity<SessionViewModel>,
    workspace_index: Option<WorkspaceIndexHandle>,
    editor: Entity<TextEditor>,
    at_popup: Entity<AtPopupView>,
    dismissed_mention: Option<(usize, String)>,
    session_subscription: Subscription,
    _editor_subscription: Subscription,
    _at_popup_subscription: Subscription,
}

impl fmt::Debug for ComposerView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComposerView")
            .field("has_workspace_index", &self.workspace_index.is_some())
            .field("dismissed_mention", &self.dismissed_mention)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<ComposerEvent> for ComposerView {}

impl Focusable for ComposerView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle()
    }
}

impl ComposerView {
    /// Construct a [`ComposerView`] bound to `session` and an optional [`WorkspaceIndexHandle`].
    pub fn new(
        session: Entity<SessionViewModel>,
        workspace_index: Option<WorkspaceIndexHandle>,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            TextEditor::new(
                TextEditorMode::Multiline {
                    min_rows: COMPOSER_MIN_ROWS,
                    max_rows: COMPOSER_MAX_ROWS,
                },
                "Ask Medal anything, drop files, or type @ to mention...",
                cx,
            )
            .with_borderless(true)
        });
        let at_popup = cx.new(|_cx| AtPopupView::new());

        let editor_subscription =
            cx.subscribe(&editor, |this, _editor, event: &TextEditorEvent, cx| {
                this.handle_editor_event(event, cx);
            });

        let at_popup_subscription = cx.subscribe(
            &at_popup,
            |this, _popup, event: &AtPopupEvent, cx| match event {
                AtPopupEvent::Selected(selection) => this.apply_at_selection(selection, cx),
                AtPopupEvent::Dismissed => cx.notify(),
            },
        );

        let session_subscription = Self::observe_session(&session, cx);

        let mut view = Self {
            session,
            workspace_index,
            editor,
            at_popup,
            dismissed_mention: None,
            session_subscription,
            _editor_subscription: editor_subscription,
            _at_popup_subscription: at_popup_subscription,
        };
        view.consume_session_prefill(cx);
        view.sync_placeholder(cx);
        view
    }

    /// Rebind the composer to a newly selected tab's [`SessionViewModel`] and workspace index.
    pub fn set_session(
        &mut self,
        session: Entity<SessionViewModel>,
        workspace_index: Option<WorkspaceIndexHandle>,
        cx: &mut Context<Self>,
    ) {
        self.session = session;
        self.workspace_index = workspace_index;
        self.dismissed_mention = None;
        self.session_subscription = Self::observe_session(&self.session, cx);
        self.consume_session_prefill(cx);
        self.sync_placeholder(cx);
        self.refresh_at_popup(cx);
        cx.notify();
    }

    /// Focus the embedded multiline [`TextEditor`] inside `window`.
    pub fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
    }

    /// Access the embedded multiline [`TextEditor`] entity.
    pub const fn editor(&self) -> &Entity<TextEditor> {
        &self.editor
    }

    /// Access the embedded [`AtPopupView`] entity.
    pub const fn at_popup(&self) -> &Entity<AtPopupView> {
        &self.at_popup
    }

    /// Validate, classify, deduplicate, and stage one or more filesystem paths into `session`.
    pub fn attach_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let workspace_root = self.session.read(cx).model.workspace_root.clone();

        for path in paths {
            match classify_attachment_path(path, &workspace_root) {
                Ok(classified) => {
                    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                    let already_staged =
                        self.session
                            .read(cx)
                            .attachments
                            .iter()
                            .any(|existing| match existing {
                                AttachmentDraft::File {
                                    path: existing_path,
                                    ..
                                } => {
                                    let existing_canon = std::fs::canonicalize(existing_path)
                                        .unwrap_or_else(|_| existing_path.clone());
                                    existing_canon == canonical
                                }
                                AttachmentDraft::ClipboardImage(_) => false,
                            });
                    if !already_staged {
                        self.session.update(cx, |session, cx| {
                            session.push_attachment(classified.draft, cx);
                        });
                    }
                }
                Err(message) => {
                    cx.emit(ComposerEvent::Notice {
                        text: message,
                        is_error: true,
                    });
                }
            }
        }
        cx.notify();
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, _session, cx| {
            this.consume_session_prefill(cx);
            this.sync_placeholder(cx);
            cx.notify();
        })
    }

    fn consume_session_prefill(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).composer_prefill.is_none() {
            return;
        }
        let prefill = self
            .session
            .update(cx, SessionViewModel::take_composer_prefill);
        if let Some(text) = prefill {
            self.dismissed_mention = None;
            self.editor
                .update(cx, |editor, cx| editor.set_text(text, cx));
            self.refresh_at_popup(cx);
        }
    }

    fn sync_placeholder(&self, cx: &mut Context<Self>) {
        let is_busy = self.session.read(cx).model.is_busy;
        let placeholder = if is_busy {
            "Type a steering message while Medal is running..."
        } else {
            "Ask Medal anything, drop files, or type @ to mention..."
        };
        self.editor
            .update(cx, |ed, cx| ed.set_placeholder(placeholder, cx));
    }

    fn handle_editor_event(&mut self, event: &TextEditorEvent, cx: &mut Context<Self>) {
        match event {
            TextEditorEvent::Submit => self.handle_submit(cx),
            TextEditorEvent::Cancel => self.handle_cancel(cx),
            TextEditorEvent::PasteImage(img) => self.handle_paste_image(img.clone(), cx),
            TextEditorEvent::Change(_) | TextEditorEvent::CursorMoved { .. } => {
                self.refresh_at_popup(cx);
                cx.notify();
            }
            TextEditorEvent::Focus | TextEditorEvent::Blur => cx.notify(),
        }
    }

    fn handle_submit(&mut self, cx: &mut Context<Self>) {
        // Never submit while an IME composition session is active.
        if self.editor.read(cx).is_composing() {
            return;
        }

        if self.at_popup.read(cx).has_selection() {
            let accepted = self.at_popup.update(cx, |popup, cx| {
                let sel = popup.accept_selected();
                cx.notify();
                sel
            });
            if let Some(selection) = accepted {
                self.apply_at_selection(&selection, cx);
                return;
            }
        }

        self.submit_prompt_or_steer(cx);
    }

    fn submit_prompt_or_steer(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).text().to_owned();
        let has_attachments = !self.session.read(cx).attachments.is_empty();
        if text.trim().is_empty() && !has_attachments {
            return;
        }

        let is_busy = self.session.read(cx).model.is_busy;
        let attachments = self.session.update(cx, SessionViewModel::take_attachments);

        self.dismissed_mention = None;
        self.at_popup.update(cx, |popup, cx| {
            popup.dismiss();
            cx.notify();
        });
        self.editor.update(cx, TextEditor::clear);

        let command = if is_busy {
            UiCommand::Steer { text, attachments }
        } else {
            UiCommand::Prompt { text, attachments }
        };
        cx.emit(ComposerEvent::SendCommand(command));
        cx.notify();
    }

    fn handle_cancel(&mut self, cx: &mut Context<Self>) {
        if self.editor.read(cx).is_composing() {
            return;
        }

        if self.at_popup.read(cx).is_open() {
            if let Some(span) = self.at_popup.read(cx).active_span().cloned() {
                self.dismissed_mention = Some((span.byte_range.start, span.query));
            }
            self.at_popup.update(cx, |popup, cx| {
                popup.dismiss();
                cx.notify();
            });
            cx.notify();
            return;
        }

        if self.session.read(cx).model.is_busy {
            cx.emit(ComposerEvent::SendCommand(UiCommand::Cancel));
        }
    }

    fn handle_paste_image(&mut self, img: ClipboardImageData, cx: &mut Context<Self>) {
        match validate_clipboard_image(img) {
            Ok(valid) => {
                self.session.update(cx, |session, cx| {
                    session.push_attachment(AttachmentDraft::ClipboardImage(valid), cx);
                });
                cx.notify();
            }
            Err(message) => {
                cx.emit(ComposerEvent::Notice {
                    text: message,
                    is_error: true,
                });
            }
        }
    }

    fn refresh_at_popup(&mut self, cx: &mut Context<Self>) {
        // Never refresh or hijack the UI while an IME preedit session is active.
        if self.editor.read(cx).is_composing() {
            return;
        }

        let (text, cursor) = {
            let ed = self.editor.read(cx);
            (ed.text().to_owned(), ed.cursor_byte_offset())
        };

        let detected = detect_at_mention(&text, cursor);
        if let Some(span) = detected.as_ref() {
            if self
                .dismissed_mention
                .as_ref()
                .is_some_and(|(start, query)| {
                    *start == span.byte_range.start && *query == span.query
                })
            {
                return;
            }
            self.dismissed_mention = None;
        } else {
            self.dismissed_mention = None;
        }

        let index = self.workspace_index.clone();
        self.at_popup.update(cx, |popup, cx| {
            popup.update_from_span(detected, index.as_ref());
            cx.notify();
        });
    }

    fn apply_at_selection(&mut self, selection: &AtMentionSelection, cx: &mut Context<Self>) {
        let mut replacement = selection.replacement.clone();
        let trailing_space_exists = self
            .editor
            .read(cx)
            .text()
            .get(selection.replace_range.end..)
            .is_some_and(|rest| rest.starts_with(' '));
        if trailing_space_exists && replacement.ends_with(' ') {
            replacement.pop();
        }

        self.dismissed_mention = None;
        self.editor.update(cx, |editor, cx| {
            editor.replace_byte_range(selection.replace_range.clone(), &replacement, cx);
        });
        self.at_popup.update(cx, |popup, cx| {
            popup.dismiss();
            cx.notify();
        });
        cx.notify();
    }

    /// Capture-phase key handler for `@path` popup navigation (`Up` / `Down` / `Tab`).
    ///
    /// Strictly yields immediately when `editor.is_composing()` so macOS CJK IME candidate
    /// navigation is never intercepted.
    fn on_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor.read(cx).is_composing() {
            return;
        }

        if !self.at_popup.read(cx).has_selection() {
            return;
        }

        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return;
        }

        match event.keystroke.key.as_str() {
            "up" => {
                self.at_popup.update(cx, |popup, cx| {
                    popup.select_prev();
                    cx.notify();
                });
                cx.stop_propagation();
            }
            "down" => {
                self.at_popup.update(cx, |popup, cx| {
                    popup.select_next();
                    cx.notify();
                });
                cx.stop_propagation();
            }
            "tab" => {
                let accepted = self.at_popup.update(cx, |popup, cx| {
                    let sel = popup.accept_selected();
                    cx.notify();
                    sel
                });
                if let Some(selection) = accepted {
                    self.apply_at_selection(&selection, cx);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn render_attachment_strip(
        attachments: &[AttachmentDraft],
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut strip = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .px(MedalTheme::space_3())
            .pt(px(10.0))
            .pb(px(2.0));

        for (idx, draft) in attachments.iter().enumerate() {
            let (kind_label, kind_tone, size_label) = attachment_chip_meta(draft);
            let label = draft.display_label().to_owned();

            let mut chip = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .pl(px(6.0))
                .pr(px(4.0))
                .py(px(3.0))
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_sidebar)
                .border_1()
                .border_color(theme.border)
                .child(chrome::badge(kind_label, kind_tone, theme))
                .child(
                    div()
                        .max_w(px(200.0))
                        .truncate()
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_primary)
                        .child(SharedString::from(label)),
                );

            if let Some(size_text) = size_label {
                chip = chip.child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_muted)
                        .child(SharedString::from(size_text)),
                );
            }

            let remove_hover = theme.bg_surface_hover;
            let remove_text = theme.text_muted;
            let remove_hover_text = theme.danger;

            chip = chip.child(
                div()
                    .id(("composer-remove-attachment", idx))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(MedalTheme::radius_sm())
                    .text_size(MedalTheme::text_xs())
                    .text_color(remove_text)
                    .cursor_pointer()
                    .hover(move |s| s.bg(remove_hover).text_color(remove_hover_text))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.session.update(cx, |session, cx| {
                            let _ = session.remove_attachment(idx, cx);
                        });
                        cx.notify();
                    }))
                    .child("×"),
            );

            strip = strip.child(chip);
        }

        strip
    }

    fn render_bottom_bar(
        policy_mode: PolicyMode,
        is_busy: bool,
        can_send: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (mode_label, mode_tone) = policy_mode_badge(policy_mode);

        let left = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(MedalTheme::space_2())
            .child(chrome::pill(mode_label, mode_tone, theme))
            .child(
                chrome::button(
                    "composer-attach-btn",
                    "+ Attach",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|_this, _ev, _window, cx| {
                    cx.emit(ComposerEvent::OpenAttachPicker);
                })),
            )
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("Drop files or @mention"),
            );

        let right = div()
            .flex()
            .items_center()
            .gap(MedalTheme::space_2())
            .child(render_composer_hints(is_busy, theme))
            .child(Self::render_action_buttons(is_busy, can_send, theme, cx));

        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_2())
            .px(MedalTheme::space_3())
            .py(px(8.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(left)
            .child(right)
    }

    fn render_action_buttons(
        is_busy: bool,
        can_send: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if is_busy {
            let mut steer_btn = chrome::button(
                "composer-steer-btn",
                "Steer",
                if can_send {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                },
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.submit_prompt_or_steer(cx);
            }));
            if !can_send {
                steer_btn = steer_btn.opacity(0.5);
            }

            return div()
                .flex()
                .items_center()
                .gap(MedalTheme::space_2())
                .child(
                    chrome::button(
                        "composer-stop-btn",
                        "Stop",
                        ButtonVariant::Danger,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(|_this, _ev, _window, cx| {
                        cx.emit(ComposerEvent::SendCommand(UiCommand::Cancel));
                    })),
                )
                .child(steer_btn);
        }

        let mut send_btn = chrome::button(
            "composer-send-btn",
            "Send",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.submit_prompt_or_steer(cx);
        }));
        if !can_send {
            send_btn = send_btn.opacity(0.45);
        }

        div().flex().items_center().child(send_btn)
    }
}

fn render_composer_hints(is_busy: bool, theme: &MedalTheme) -> gpui::Div {
    let (k1, l1, k2, l2) = if is_busy {
        ("↩", "steer", "Esc", "cancel")
    } else {
        ("⇧↩", "newline", "↩", "send")
    };
    div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(chrome::kbd_hint(k1, theme))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(l1),
        )
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("·"),
        )
        .child(chrome::kbd_hint(k2, theme))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(l2),
        )
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);

        let (policy_mode, is_busy, attachments) = {
            let state = self.session.read(cx);
            (
                state.model.policy_mode,
                state.model.is_busy,
                state.attachments.clone(),
            )
        };

        let editor_focused = self.editor.read(cx).focus_handle().is_focused(window);
        let has_text = !self.editor.read(cx).text().trim().is_empty();
        let can_send = has_text || !attachments.is_empty();
        let popup_open = self.at_popup.read(cx).is_open();

        let drop_border = theme.accent;
        let drop_bg = theme.accent_subtle;

        let mut card = chrome::card_shell(&theme)
            .id("composer-drop-zone")
            .w_full()
            .overflow_hidden()
            .border_color(if editor_focused {
                theme.border_focus
            } else {
                theme.border
            })
            .drag_over::<ExternalPaths>(move |style, _paths, _window, _cx| {
                style.border_color(drop_border).bg(drop_bg)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.attach_paths(paths.paths(), cx);
            }));

        if !attachments.is_empty() {
            card = card.child(Self::render_attachment_strip(&attachments, &theme, cx));
        }

        card = card
            .child(
                div()
                    .w_full()
                    .px(MedalTheme::space_3())
                    .py(px(10.0))
                    .child(self.editor.clone()),
            )
            .child(Self::render_bottom_bar(
                policy_mode,
                is_busy,
                can_send,
                &theme,
                cx,
            ));

        let mut anchor = div()
            .w_full()
            .max_w(px(860.0))
            .relative()
            .flex()
            .flex_col()
            .capture_key_down(cx.listener(Self::on_capture_key_down));

        if popup_open {
            anchor = anchor.child(
                div()
                    .absolute()
                    .bottom_full()
                    .left_0()
                    .right_0()
                    .mb(MedalTheme::space_2())
                    .child(self.at_popup.clone()),
            );
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .px(MedalTheme::space_4())
            .pt(MedalTheme::space_2())
            .pb(MedalTheme::space_3())
            .child(anchor.child(card))
    }
}

fn read_file_prefix(path: &Path, max_bytes: usize, display_name: &str) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path)
        .map_err(|err| format!("Failed to open '{display_name}': {err}"))?;
    let mut buf = Vec::with_capacity(max_bytes);
    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    file.take(cap)
        .read_to_end(&mut buf)
        .map_err(|err| format!("Failed to read '{display_name}': {err}"))?;
    Ok(buf)
}

fn compute_display_name(path: &Path, workspace_root: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        let s = normalize_posix(rel);
        if !s.is_empty() {
            return s;
        }
    }
    if let (Ok(canon_path), Ok(canon_ws)) = (
        std::fs::canonicalize(path),
        std::fs::canonicalize(workspace_root),
    ) && let Ok(rel) = canon_path.strip_prefix(&canon_ws)
    {
        let s = normalize_posix(rel);
        if !s.is_empty() {
            return s;
        }
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

fn normalize_posix(rel: &Path) -> String {
    let mut out = String::new();
    for component in rel.components() {
        let part = component.as_os_str().to_string_lossy();
        if part.is_empty() || part == "." {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&part);
    }
    out
}

fn infer_text_mime(path: &Path) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md" | "markdown") => Some("text/markdown".to_owned()),
        Some("json") => Some("application/json".to_owned()),
        Some("txt" | "rs" | "toml" | "py" | "ts" | "tsx" | "js" | "jsx" | "yaml" | "yml") => {
            Some("text/plain".to_owned())
        }
        _ => None,
    }
}

fn attachment_chip_meta(draft: &AttachmentDraft) -> (&'static str, BadgeTone, Option<String>) {
    match draft {
        AttachmentDraft::ClipboardImage(img) => (
            "IMG",
            BadgeTone::Info,
            Some(format_byte_size(
                u64::try_from(img.bytes.len()).unwrap_or(u64::MAX),
            )),
        ),
        AttachmentDraft::File {
            path,
            byte_len,
            mime_type,
            ..
        } => {
            let size = byte_len.map(format_byte_size);
            if mime_type.as_deref() == Some("inode/directory") || path.is_dir() {
                return ("DIR", BadgeTone::Accent, None);
            }
            if draft.is_image() {
                return ("IMG", BadgeTone::Info, size);
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if mime_type.as_deref() == Some("application/pdf") || ext.as_deref() == Some("pdf") {
                return ("PDF", BadgeTone::Warning, size);
            }
            if ext.as_deref() == Some("ipynb") {
                return ("NB", BadgeTone::Success, size);
            }
            ("FILE", BadgeTone::Neutral, size)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{EntityInputHandler as _, TestAppContext};
    use tempfile::tempdir;

    use crate::runtime::TokioRuntime;
    use crate::state::types::TabId;

    use super::*;

    fn valid_png_bytes() -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png
    }

    #[test]
    fn validates_clipboard_image_signature_and_size() {
        let ok = validate_clipboard_image(ClipboardImageData {
            media_type: "application/octet-stream".to_owned(),
            bytes: valid_png_bytes(),
            suggested_name: "clip-1.png".to_owned(),
        })
        .expect("valid png");
        assert_eq!(ok.media_type, "image/png");

        let bad = validate_clipboard_image(ClipboardImageData {
            media_type: "image/png".to_owned(),
            bytes: b"not really an image".to_vec(),
            suggested_name: "fake.png".to_owned(),
        });
        assert!(bad.is_err());

        let empty = validate_clipboard_image(ClipboardImageData {
            media_type: "image/png".to_owned(),
            bytes: Vec::new(),
            suggested_name: "empty.png".to_owned(),
        });
        assert!(empty.is_err());
    }

    #[test]
    fn classifies_dropped_images_pdfs_workspace_files_dirs_and_rejects_binaries() {
        let dir = tempdir().expect("create tempdir");
        let root = dir.path();

        let img_path = root.join("shot.png");
        std::fs::write(&img_path, valid_png_bytes()).expect("write png");
        let img = classify_attachment_path(&img_path, root).expect("classify png");
        assert_eq!(img.kind, DroppedAttachmentKind::ImageFile);
        assert!(img.draft.is_image());
        assert_eq!(img.draft.display_label(), "shot.png");

        let pdf_path = root.join("docs/spec.pdf");
        std::fs::create_dir_all(root.join("docs")).expect("mkdir docs");
        std::fs::write(&pdf_path, b"%PDF-1.7\nhello").expect("write pdf");
        let pdf = classify_attachment_path(&pdf_path, root).expect("classify pdf");
        assert_eq!(pdf.kind, DroppedAttachmentKind::PdfFile);
        assert_eq!(pdf.draft.display_label(), "docs/spec.pdf");

        let rs_path = root.join("src/main.rs");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(&rs_path, "fn main() {}\n").expect("write rs");
        let rs = classify_attachment_path(&rs_path, root).expect("classify rs");
        assert_eq!(rs.kind, DroppedAttachmentKind::WorkspaceFile);
        assert_eq!(rs.draft.display_label(), "src/main.rs");

        let sub_dir = classify_attachment_path(&root.join("src"), root).expect("classify dir");
        assert_eq!(sub_dir.kind, DroppedAttachmentKind::Directory);
        assert_eq!(sub_dir.draft.display_label(), "src/");

        let bin_path = root.join("blob.bin");
        std::fs::write(&bin_path, b"\x00\x01\x02binary").expect("write bin");
        assert!(classify_attachment_path(&bin_path, root).is_err());
    }

    struct ComposerTestFixture<'a> {
        session: Entity<SessionViewModel>,
        composer: Entity<ComposerView>,
        events: Rc<RefCell<Vec<ComposerEvent>>>,
        vcx: &'a mut gpui::VisualTestContext,
    }

    fn setup_composer_fixture<'a>(
        ws_root: &Path,
        prefill: Option<&str>,
        index: Option<&WorkspaceIndexHandle>,
        cx: &'a mut TestAppContext,
    ) -> ComposerTestFixture<'a> {
        let events: Rc<RefCell<Vec<ComposerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();
        let session_slot: Rc<RefCell<Option<Entity<SessionViewModel>>>> =
            Rc::new(RefCell::new(None));
        let session_slot_clone = session_slot.clone();
        let ws_buf = ws_root.to_path_buf();
        let prefill_owned = prefill.map(str::to_owned);
        let index_owned = index.cloned();

        let (composer, vcx) = cx.add_window_view(|window, cx| {
            let session = cx.new(|_cx| {
                let mut vm = SessionViewModel::new(TabId::new(), ws_buf.clone());
                vm.composer_prefill.clone_from(&prefill_owned);
                vm
            });
            *session_slot_clone.borrow_mut() = Some(session.clone());
            let view = ComposerView::new(session, index_owned.clone(), cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &ComposerEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            window.activate_window();
            view.focus_editor(window, cx);
            view
        });
        vcx.run_until_parked();
        let session = session_slot.borrow().clone().expect("session entity");
        ComposerTestFixture {
            session,
            composer,
            events,
            vcx,
        }
    }

    #[gpui::test]
    fn composer_consumes_prefill_guards_ime_and_completes_at_mentions(cx: &mut TestAppContext) {
        let dir = tempdir().expect("create tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
        std::fs::write(dir.path().join("src/alpha.rs"), "pub fn a() {}\n").expect("write alpha");
        std::fs::write(dir.path().join("src/bravo.rs"), "pub fn b() {}\n").expect("write bravo");

        let rt = TokioRuntime::new().expect("tokio runtime");
        let (index_handle, ready_rx) = WorkspaceIndexHandle::spawn(&rt, dir.path().to_path_buf());
        let _ = rt.handle().block_on(async { ready_rx.recv().await });

        let ComposerTestFixture {
            session,
            composer,
            events,
            vcx,
        } = setup_composer_fixture(dir.path(), Some("rewound prompt"), Some(&index_handle), cx);

        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor().read(cx).text(), "rewound prompt");
        });
        session.read_with(vcx, |s, _| assert_eq!(s.composer_prefill, None));

        composer.update(vcx, |view, cx| {
            view.editor()
                .update(cx, |ed, cx| ed.set_text("check @src/", cx));
        });
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            let popup = view.at_popup().read(cx);
            assert!(popup.has_selection());
            assert_eq!(popup.matches().len(), 2);
            assert_eq!(popup.matches()[0].relative_path, "src/alpha.rs");
            assert_eq!(popup.matches()[1].relative_path, "src/bravo.rs");
            assert_eq!(popup.selected_index(), 0);
        });

        // IME guard: while composing, Down/Tab/Enter MUST NOT hijack popup or submit
        composer.update_in(vcx, |view, window, cx| {
            view.editor().update(cx, |ed, cx| {
                ed.replace_and_mark_text_in_range(None, "zhong", Some(5..5), window, cx);
            });
        });
        events.borrow_mut().clear();
        vcx.simulate_keystrokes("down tab enter");
        vcx.run_until_parked();
        assert!(events.borrow().is_empty());

        composer.update_in(vcx, |view, window, cx| {
            view.editor().update(cx, |ed, cx| {
                ed.unmark_text(window, cx);
                ed.set_text("check @src/", cx);
            });
        });
        vcx.run_until_parked();

        // Down moves highlight to index 1 (`src/bravo.rs`), Tab accepts it
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.at_popup().read(cx).selected_index(), 1);
        });
        vcx.simulate_keystrokes("tab");
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert!(!view.at_popup().read(cx).is_open());
            assert_eq!(view.editor().read(cx).text(), "check @src/bravo.rs ");
        });
    }

    #[gpui::test]
    fn composer_emits_prompt_steer_cancel_and_stages_clipboard_images(cx: &mut TestAppContext) {
        let dir = tempdir().expect("create tempdir");
        let ComposerTestFixture {
            session,
            composer,
            events,
            vcx,
        } = setup_composer_fixture(dir.path(), None, None, cx);

        // Clipboard image paste stages into session attachments
        vcx.write_to_clipboard(gpui::ClipboardItem::from(gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            valid_png_bytes(),
        )));
        vcx.simulate_keystrokes("cmd-v");
        vcx.run_until_parked();
        session.read_with(vcx, |s, _| {
            assert_eq!(s.attachments.len(), 1);
            assert!(s.attachments[0].is_image());
        });

        // Idle Enter emits UiCommand::Prompt with staged attachment, then clears both
        composer.update(vcx, |view, cx| {
            view.editor()
                .update(cx, |ed, cx| ed.set_text("describe this", cx));
        });
        events.borrow_mut().clear();
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::Prompt { text, attachments })]
                if text == "describe this" && attachments.len() == 1
        ));
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor().read(cx).text(), "");
        });
        session.read_with(vcx, |s, _| assert!(s.attachments.is_empty()));

        // Busy Enter emits Steer, Busy Escape emits Cancel
        session.update(vcx, |s, cx| {
            s.model.is_busy = true;
            cx.notify();
        });
        composer.update(vcx, |view, cx| {
            view.editor()
                .update(cx, |ed, cx| ed.set_text("focus on tests", cx));
        });
        events.borrow_mut().clear();
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::Steer { text, .. })] if text == "focus on tests"
        ));

        events.borrow_mut().clear();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::Cancel)]
        ));
    }
}
