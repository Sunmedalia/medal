//! Sleek multiline chat composer — single home for Model, Effort, Policy, attachments,
//! `@path` autocomplete, clipboard image paste, and Finder drag-and-drop.

use std::collections::HashSet;
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, ClickEvent, Context, Corner, Deferred, Div, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, anchored, deferred, div,
    point, px,
};
use medal_protocol::{PolicyMode, ThinkingConfig};
use medal_tools::multimodal::{
    MAX_IMAGE_BYTES, MAX_IPYNB_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime,
};

use crate::runtime::protocol::{AttachmentDraft, ClipboardImageData, UiCommand};
use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::SessionViewModel;
use crate::theme::MedalTheme;
use crate::ui::at_popup::{AtMentionSelection, AtPopupEvent, AtPopupView, detect_at_mention};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, TextEditorMode, chrome,
};
use crate::ui::titlebar::{
    format_model_effort_label, policy_mode_description, policy_mode_label, policy_mode_tone,
    truncate_label,
};

const COMPOSER_MIN_ROWS: usize = 2;
const COMPOSER_MAX_ROWS: usize = 10;
const MAX_WORKSPACE_FILE_DROP_BYTES: usize = 10 * 1024 * 1024;
const SNIFF_BYTES_LEN: usize = 512;

/// Policy modes displayed in the anchored composer policy popover in ascending permissiveness.
const POLICY_MENU_ORDER: [PolicyMode; 5] = [
    PolicyMode::Plan,
    PolicyMode::Standard,
    PolicyMode::AutoEdit,
    PolicyMode::BypassApprovals,
    PolicyMode::Yolo,
];

/// Events emitted by [`ComposerView`] for the workbench shell to handle.
#[derive(Debug, Clone)]
pub enum ComposerEvent {
    /// Dispatch a [`UiCommand`] (`Prompt`, `Steer`, or `Cancel`) to the active session bridge.
    SendCommand(UiCommand),
    /// Open the native file picker to attach one or more files to the active session.
    OpenAttachPicker,
    /// Open the fuzzy model & reasoning effort picker modal.
    OpenModelPicker,
    /// Pick a new workspace folder.
    OpenProject,
    /// Show repository status for the workspace.
    OpenGit,
    /// Open Settings directly on the Models & Providers section (when provider is unconfigured).
    OpenModelsSettings,
    /// Explicitly select a target [`PolicyMode`] from the anchored policy popover.
    SelectPolicyMode(PolicyMode),
    /// Cycle the active session's [`PolicyMode`].
    CyclePolicyMode,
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
    (policy_mode_label(mode), policy_mode_tone(mode))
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

/// Compact snapshot of [`SessionViewModel`] domains that affect [`ComposerView`] rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ComposerSessionSnapshot {
    composer_rev: u64,
    context_rev: u64,
    header_rev: u64,
    is_busy: bool,
    policy_mode: PolicyMode,
    provider_ready: bool,
    attachments_len: usize,
    has_prefill: bool,
    git_branch: Option<String>,
    workspace_root: PathBuf,
}

impl ComposerSessionSnapshot {
    fn capture(vm: &SessionViewModel) -> Self {
        let revs = vm.revisions();
        Self {
            composer_rev: revs.composer,
            context_rev: revs.context,
            header_rev: revs.header,
            is_busy: vm.model.is_busy,
            policy_mode: vm.model.policy_mode,
            provider_ready: vm.model.provider_ready,
            attachments_len: vm.attachments.len(),
            has_prefill: vm.composer_prefill.is_some(),
            git_branch: vm.model.git_branch.clone(),
            workspace_root: vm.model.workspace_root.clone(),
        }
    }
}

/// Multiline composer card with embedded [`TextEditor`], `@path` popup, staged attachments strip,
/// interactive Model · Effort & Policy controls, drag-and-drop, and Send / Steer / Stop actions.
pub struct ComposerView {
    session: Entity<SessionViewModel>,
    workspace_index: Option<WorkspaceIndexHandle>,
    editor: Entity<TextEditor>,
    at_popup: Entity<AtPopupView>,
    pub(super) context_open: bool,
    compact_input: Entity<TextEditor>,
    _compact_subscription: Subscription,
    policy_cursor: Option<PolicyMode>,
    dismissed_mention: Option<(usize, String)>,
    observed_snapshot: ComposerSessionSnapshot,
    session_subscription: Subscription,
    _editor_subscription: Subscription,
    _at_popup_subscription: Subscription,
}

impl fmt::Debug for ComposerView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComposerView")
            .field("has_workspace_index", &self.workspace_index.is_some())
            .field("policy_menu_open", &self.policy_cursor.is_some())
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
                "Ask Medal...",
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
        let observed_snapshot = ComposerSessionSnapshot::capture(session.read(cx));

        let compact_input =
            cx.new(|cx| TextEditor::single_line("Optional focus instructions…", cx));
        let compact_sub = cx.subscribe(&compact_input, |this, _, event, cx| match event {
            TextEditorEvent::Submit => this.trigger_compact(cx),
            TextEditorEvent::Cancel => {
                let _ = this.close_context(cx);
            }
            _ => {}
        });
        let mut view = Self {
            context_open: false,
            compact_input,
            _compact_subscription: compact_sub,
            session,
            workspace_index,
            editor,
            at_popup,
            policy_cursor: None,
            dismissed_mention: None,
            observed_snapshot,
            session_subscription,
            _editor_subscription: editor_subscription,
            _at_popup_subscription: at_popup_subscription,
        };
        view.consume_session_prefill(cx);
        view.sync_placeholder(cx);
        view
    }

    /// Rebind the composer to a newly selected [`SessionViewModel`] and workspace index.
    pub fn set_session(
        &mut self,
        session: Entity<SessionViewModel>,
        workspace_index: Option<WorkspaceIndexHandle>,
        cx: &mut Context<Self>,
    ) {
        self.close_context(cx);
        self.compact_input.update(cx, TextEditor::clear);
        self.session = session;
        self.workspace_index = workspace_index;
        self.policy_cursor = None;
        self.dismissed_mention = None;
        self.observed_snapshot = ComposerSessionSnapshot::capture(self.session.read(cx));
        self.session_subscription = Self::observe_session(&self.session, cx);
        self.consume_session_prefill(cx);
        self.sync_placeholder(cx);
        self.refresh_at_popup(cx);
        cx.notify();
    }

    pub(crate) fn trigger_compact(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).model.is_busy {
            return;
        }
        let trimmed = self.compact_input.read(cx).text().trim().to_owned();
        let instructions = (!trimmed.is_empty()).then_some(trimmed);
        cx.emit(ComposerEvent::SendCommand(UiCommand::Compact {
            instructions,
        }));
        self.compact_input.update(cx, TextEditor::clear);
        cx.notify();
    }

    pub(crate) fn compact_editor(&self) -> &Entity<TextEditor> {
        &self.compact_input
    }
    pub(crate) fn session(&self) -> &Entity<SessionViewModel> {
        &self.session
    }
    pub(crate) fn close_context(&mut self, cx: &mut Context<Self>) -> bool {
        let open = std::mem::take(&mut self.context_open);
        if open {
            cx.notify();
        }
        open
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

    /// Whether the anchored policy selector popover is currently open.
    pub const fn is_policy_menu_open(&self) -> bool {
        self.policy_cursor.is_some()
    }

    /// Dismiss the anchored policy selector popover if open.
    pub fn close_policy_menu(&mut self, cx: &mut Context<Self>) {
        if self.policy_cursor.is_some() {
            self.policy_cursor = None;
            cx.notify();
        }
    }

    /// Validate, classify, deduplicate, and stage one or more filesystem paths into `session`
    /// without blocking the UI thread on disk I/O.
    pub fn attach_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let target_session = self.session.clone();
        let (workspace_root, existing_paths) = {
            let vm = self.session.read(cx);
            let existing: Vec<PathBuf> = vm
                .attachments
                .iter()
                .filter_map(|draft| match draft {
                    AttachmentDraft::File { path, .. } => Some(path.clone()),
                    AttachmentDraft::ClipboardImage(_) => None,
                })
                .collect();
            (vm.model.workspace_root.clone(), existing)
        };
        let requested_paths = paths.to_vec();

        let task = cx.background_executor().spawn(async move {
            let mut seen_canonical: HashSet<PathBuf> = existing_paths
                .into_iter()
                .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
                .collect();
            let mut results: Vec<Result<AttachmentDraft, String>> =
                Vec::with_capacity(requested_paths.len());

            for path in requested_paths {
                match classify_attachment_path(&path, &workspace_root) {
                    Ok(classified) => {
                        let canonical =
                            std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        if seen_canonical.insert(canonical) {
                            results.push(Ok(classified.draft));
                        }
                    }
                    Err(message) => results.push(Err(message)),
                }
            }
            results
        });

        cx.spawn(async move |weak, cx| {
            let results = task.await;
            let _ = weak.update(cx, |this, cx| {
                if this.session != target_session {
                    return;
                }
                let mut staged_any = false;
                for result in results {
                    match result {
                        Ok(draft) => {
                            let duplicate =
                                this.session.read(cx).attachments.iter().any(|existing| {
                                    match (existing, &draft) {
                                        (
                                            AttachmentDraft::File { path: a, .. },
                                            AttachmentDraft::File { path: b, .. },
                                        ) => a == b,
                                        _ => false,
                                    }
                                });
                            if !duplicate {
                                this.session.update(cx, |session, cx| {
                                    session.push_attachment(draft, cx);
                                });
                                staged_any = true;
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
                if staged_any {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let next = ComposerSessionSnapshot::capture(session.read(cx));
            if next != this.observed_snapshot {
                this.observed_snapshot = next;
                this.consume_session_prefill(cx);
                this.sync_placeholder(cx);
                cx.notify();
            }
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
            self.close_context(cx);
            self.dismissed_mention = None;
            self.editor
                .update(cx, |editor, cx| editor.set_text(text, cx));
            self.refresh_at_popup(cx);
        }
    }

    fn sync_placeholder(&self, cx: &mut Context<Self>) {
        let is_busy = self.session.read(cx).model.is_busy;
        let placeholder = if is_busy {
            "Steer current turn..."
        } else {
            "Ask Medal..."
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
        } else if self.at_popup.read(cx).is_open() {
            // Popup is still indexing workspace files for an active `@` mention; avoid submitting
            // an incomplete `@query` until matches arrive or the user presses Escape.
            return;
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

        self.policy_cursor = None;
        self.dismissed_mention = None;
        self.at_popup.update(cx, |popup, cx| {
            if popup.dismiss_changed() {
                cx.notify();
            }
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

        if self.policy_cursor.is_some() {
            self.policy_cursor = None;
            cx.notify();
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

    /// Recompute `@path` popup matches against the current workspace index.
    pub fn refresh_at_popup(&mut self, cx: &mut Context<Self>) {
        let (is_composing, detected) = {
            let ed = self.editor.read(cx);
            if ed.is_composing() {
                (true, None)
            } else {
                (false, detect_at_mention(ed.text(), ed.cursor_byte_offset()))
            }
        };

        if is_composing {
            // Dismiss any open popup when IME composition starts so stale byte ranges cannot
            // overwrite preedit text out from under AppKit.
            if self.at_popup.read(cx).is_open() {
                self.at_popup.update(cx, |popup, cx| {
                    if popup.dismiss_changed() {
                        cx.notify();
                    }
                });
            }
            return;
        }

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
            if !self.at_popup.read(cx).is_open() {
                return;
            }
        }

        let index = self.workspace_index.clone();
        self.at_popup.update(cx, |popup, cx| {
            if popup.update_from_span_changed(detected, index.as_ref()) {
                cx.notify();
            }
        });
        if self.at_popup.read(cx).is_open() {
            self.policy_cursor = None;
        }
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
            if popup.dismiss_changed() {
                cx.notify();
            }
        });
        cx.notify();
    }

    /// Handle permission menu and `@path` navigation before the editor receives the key.
    ///
    /// Strictly yields immediately when `editor.is_composing()` so macOS CJK IME candidate
    /// navigation is never intercepted.
    fn on_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.context_open || self.editor.read(cx).is_composing() {
            return;
        }

        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        if let Some(cursor) = self.policy_cursor {
            let modes = POLICY_MENU_ORDER;
            let index = modes.iter().position(|m| *m == cursor).unwrap_or_default();
            match event.keystroke.key.as_str() {
                "up" => self.policy_cursor = Some(modes[(index + modes.len() - 1) % modes.len()]),
                "down" => self.policy_cursor = Some(modes[(index + 1) % modes.len()]),
                "enter" => {
                    self.policy_cursor = None;
                    if cursor != self.session.read(cx).model.policy_mode {
                        cx.emit(ComposerEvent::SelectPolicyMode(cursor));
                    }
                }
                "escape" => self.policy_cursor = None,
                _ => {
                    self.close_policy_menu(cx);
                    return;
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let popup_open = self.at_popup.read(cx).is_open();
        let has_selection = self.at_popup.read(cx).has_selection();
        if !popup_open {
            return;
        }
        if !has_selection {
            if matches!(event.keystroke.key.as_str(), "tab" | "enter") {
                cx.stop_propagation();
            }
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

            chip = chip.child(
                div()
                    .id(("composer-remove-attachment", idx))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(MedalTheme::radius_sm())
                    .cursor_pointer()
                    .hover(move |s| s.bg(remove_hover))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.session.update(cx, |session, cx| {
                            let _ = session.remove_attachment(idx, cx);
                        });
                        cx.notify();
                    }))
                    .child(icons::icon_xs(IconName::X, remove_text)),
            );

            strip = strip.child(chip);
        }

        strip
    }

    fn render_model_pill(
        model_id: &str,
        thinking: &ThinkingConfig,
        provider_ready: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let label = if provider_ready {
            let name = model_id.rsplit('/').next().unwrap_or(model_id);
            format_model_effort_label(&truncate_label(name, 28), thinking)
        } else {
            "Configure model".to_owned()
        };
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;
        div()
            .id("composer-model-pill")
            .debug_selector(|| "composer-model".into())
            .flex()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(px(5.0))
            .h(px(28.))
            .px(px(8.0))
            .rounded(px(8.))
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_primary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.policy_cursor = None;
                if provider_ready {
                    cx.emit(ComposerEvent::OpenModelPicker);
                } else {
                    cx.emit(ComposerEvent::OpenModelsSettings);
                }
                cx.notify();
            }))
            .child(div().min_w_0().truncate().child(label))
            .child(icons::icon_xs(IconName::ChevronDown, theme.text_secondary))
    }

    fn render_policy_control(
        &self,
        mode: PolicyMode,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let hover = theme.bg_surface_hover;
        let open = self.is_policy_menu_open();
        let color = if mode == PolicyMode::Yolo {
            theme.danger
        } else {
            theme.text_primary
        };
        let policy_icon = if mode == PolicyMode::Yolo {
            icons::icon_sm(IconName::ShieldAlert, color).into_any_element()
        } else {
            chrome::toolbar_icon(chrome::ToolbarIcon::Permissions, color).into_any_element()
        };
        let trigger = div()
            .id("composer-policy-pill")
            .debug_selector(|| "composer-mode".into())
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(28.))
            .px(px(8.))
            .rounded(px(8.))
            .when(open, |el| el.bg(theme.bg_surface_hover))
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.close_context(cx);
                    this.focus_editor(window, cx);
                    this.policy_cursor = (!open && !ev.modifiers.shift).then_some(mode);
                    if ev.modifiers.shift {
                        cx.emit(ComposerEvent::CyclePolicyMode);
                    }
                    cx.notify();
                }),
            )
            .child(policy_icon)
            .child(policy_mode_label(mode))
            .child(chrome::toolbar_icon(
                chrome::ToolbarIcon::Chevron(open),
                color,
            ));

        div()
            .relative()
            .flex_shrink_0()
            .child(trigger)
            .children(self.policy_cursor.map(|cursor| {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(Self::render_policy_popover(mode, cursor, theme, cx))
            }))
    }

    fn render_policy_popover(
        active: PolicyMode,
        cursor: PolicyMode,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Deferred {
        let mut menu = chrome::card_shell(theme)
            .id("composer-policy-popover")
            .occlude()
            .debug_selector(|| "mode-menu".into())
            .w(px(270.))
            .p(px(5.))
            .rounded(px(13.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_policy_menu(cx)))
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(9.))
                    .h(px(26.))
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Permission mode"),
                    )
                    .child("⇧ Tab"),
            );
        for mode in POLICY_MENU_ORDER {
            let row_id =
                SharedString::from(format!("composer-policy-opt-{}", policy_mode_label(mode)));
            let hover = theme.bg_surface_hover;
            let selected = mode == active;
            let label_color = if mode == PolicyMode::Yolo {
                theme.danger
            } else {
                theme.text_primary
            };
            menu = menu.child(
                div()
                    .id(row_id)
                    .debug_selector(move || format!("mode-{}", policy_mode_label(mode)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(9.))
                    .py(px(5.))
                    .gap(px(4.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .when(mode == cursor && !selected, |row| row.bg(hover))
                    .hover(move |s| s.bg(hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_policy_menu(cx);
                        if !selected {
                            cx.emit(ComposerEvent::SelectPolicyMode(mode));
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .line_height(px(15.))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(label_color)
                                    .child(policy_mode_label(mode)),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .line_height(px(14.))
                                    .text_color(theme.text_muted)
                                    .child(policy_mode_description(mode)),
                            ),
                    )
                    .when(selected, |row| {
                        row.child(chrome::toolbar_icon(
                            chrome::ToolbarIcon::Check,
                            label_color,
                        ))
                    }),
            );
        }

        deferred(
            anchored()
                .anchor(Corner::BottomLeft)
                .snap_to_window_with_margin(px(8.))
                .offset(point(px(0.), px(-6.)))
                .child(menu),
        )
        .with_priority(2)
    }

    fn context_popup(
        &self,
        window: &Window,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Option<Deferred> {
        use crate::ui::inspector::context_tab::render_context_tab;
        self.context_open.then(|| {
            let size = window.viewport_size();
            let content = render_context_tab(self, theme, cx);
            deferred(
                anchored()
                    .anchor(Corner::BottomRight)
                    .snap_to_window_with_margin(px(8.))
                    .offset(point(px(0.), px(-6.)))
                    .child(
                        chrome::card_shell(theme)
                            .id("context-popover")
                            .debug_selector(|| "context-popover".into())
                            .occlude()
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.close_context(cx);
                            }))
                            .w(px(408.).min(size.width - px(32.)))
                            .h(px(520.).min(size.height - px(110.)))
                            .overflow_hidden()
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            .child(content),
                    ),
            )
            .with_priority(2)
        })
    }

    fn toggle_context(&mut self, was_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if was_open {
            self.close_context(cx);
            self.focus_editor(window, cx);
        } else {
            self.policy_cursor = None;
            self.context_open = true;
            cx.emit(ComposerEvent::SendCommand(UiCommand::RefreshStatus));
            cx.notify();
        }
    }

    fn render_context(&self, window: &Window, theme: &MedalTheme, cx: &mut Context<Self>) -> Div {
        use crate::ui::titlebar::context_pill_tone;
        let model = &self.session.read(cx).model;
        let usage = model
            .status
            .as_ref()
            .map(|s| &s.context)
            .filter(|b| b.context_window > 0);
        let pct = usage.map(|b| b.utilization_percent);
        let color = match context_pill_tone(pct, usage.is_some_and(|b| b.needs_compaction)) {
            BadgeTone::Warning => theme.warning,
            BadgeTone::Danger => theme.danger,
            _ => theme.accent,
        };
        let ring = context_ring(pct.unwrap_or(0), theme.border, color);
        let hover = theme.bg_surface_hover;
        let was_open = self.context_open;
        let button = div()
            .id("composer-context")
            .debug_selector(|| "composer-context".into())
            .flex()
            .items_center()
            .gap(px(5.))
            .h(px(28.))
            .px(px(7.))
            .rounded(px(8.))
            .when(was_open, |s| s.bg(hover))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_context(was_open, window, cx);
                }),
            )
            .child(ring)
            .children(pct.map(|p| {
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_secondary)
                    .child(format!("{p}%"))
            }));
        let popup = self.context_popup(window, theme, cx);
        div()
            .relative()
            .flex_shrink_0()
            .child(button)
            .child(div().absolute().right_0().top_0().children(popup))
    }

    fn render_status(&self, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        use crate::ui::inspector::context_tab::format_compact_tokens;
        let model = &self.session.read(cx).model;
        let project = crate::ui::titlebar::format_workspace_badge_name(&model.workspace_root);
        let hover = theme.bg_surface_hover;
        let was_open = self.context_open;
        let usage = model
            .status
            .as_ref()
            .map(|s| &s.context)
            .filter(|b| b.context_window > 0);
        let item = |id: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex()
                .min_w_0()
                .items_center()
                .gap(px(6.))
                .h(px(24.))
                .px(px(7.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover).text_color(theme.text_primary))
        };
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(3.))
            .mt(px(5.))
            .px(px(9.))
            .text_size(MedalTheme::text_sm())
            .text_color(theme.text_secondary)
            .child(
                item("composer-project")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerEvent::OpenProject)))
                    .child(chrome::toolbar_icon(
                        chrome::ToolbarIcon::Folder,
                        theme.text_muted,
                    ))
                    .child(div().min_w_0().truncate().child(project)),
            )
            .when_some(model.git_branch.as_ref(), |row, branch| {
                row.child(div().w(px(1.)).h(px(12.)).flex_shrink_0().bg(theme.border))
                    .child(
                        item("composer-branch")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerEvent::OpenGit)))
                            .child(chrome::toolbar_icon(
                                chrome::ToolbarIcon::Branch,
                                theme.text_muted,
                            ))
                            .child(div().min_w_0().truncate().child(branch.clone()))
                            .child(chrome::toolbar_icon(
                                chrome::ToolbarIcon::Chevron(false),
                                theme.text_muted,
                            )),
                    )
            })
            .child(div().flex_1().min_w_0())
            .children(usage.map(|b| {
                item("composer-tokens")
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.toggle_context(was_open, window, cx);
                        }),
                    )
                    .gap(px(4.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format_compact_tokens(b.total_estimated_tokens)),
                    )
                    .child(div().text_color(theme.text_muted).child(format!(
                        "/ {} tokens",
                        format_compact_tokens(b.context_window)
                    )))
            }))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_bottom_bar(
        &self,
        window: &Window,
        model_id: &str,
        thinking: &ThinkingConfig,
        provider_ready: bool,
        policy_mode: PolicyMode,
        is_busy: bool,
        can_send: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let attach_btn = chrome::svg_icon_button_sized(
            "composer-attach-btn",
            IconName::Paperclip,
            px(15.0),
            ButtonVariant::Ghost,
            theme,
        )
        .debug_selector(|| "composer-attach".into())
        .size(px(28.))
        .rounded(px(8.))
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.policy_cursor = None;
            cx.emit(ComposerEvent::OpenAttachPicker);
        }));

        let model_pill = Self::render_model_pill(model_id, thinking, provider_ready, theme, cx);
        let policy_control = self.render_policy_control(policy_mode, theme, cx);

        let context = self.render_context(window, theme, cx);
        let right = Self::render_action_buttons(is_busy, can_send, theme, cx);
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(3.))
            .px(px(9.))
            .pb(px(8.))
            .child(attach_btn)
            .child(policy_control)
            .child(div().flex_1().min_w_0())
            .child(model_pill)
            .child(context)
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
                .gap(px(6.0))
                .child(
                    div()
                        .id("composer-stop-btn")
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .gap(px(5.0))
                        .h(px(26.0))
                        .px(px(9.0))
                        .rounded(MedalTheme::radius_md())
                        .bg(theme.danger)
                        .text_color(theme.text_inverse)
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .hover({
                            let hover = theme.danger.opacity(0.90);
                            move |s| s.bg(hover)
                        })
                        .active({
                            let active = theme.danger.opacity(0.80);
                            move |s| s.bg(active)
                        })
                        .on_click(cx.listener(|_this, _ev, _window, cx| {
                            cx.emit(ComposerEvent::SendCommand(UiCommand::Cancel));
                        }))
                        .child(icons::icon(IconName::Square, px(10.0), theme.text_inverse))
                        .child("Stop"),
                )
                .child(steer_btn);
        }

        let mut send_btn = chrome::svg_icon_button_sized(
            "composer-send-btn",
            IconName::ArrowUp,
            px(15.0),
            ButtonVariant::Primary,
            theme,
        )
        .size(px(30.))
        .rounded_full()
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.submit_prompt_or_steer(cx);
        }));
        if !can_send {
            send_btn = send_btn.opacity(0.45);
        }

        div().flex().items_center().child(send_btn)
    }

    fn render_at_popup_overlay(&self, window: &Window) -> Div {
        let popup_width = (window.viewport_size().width - px(32.0)).min(px(860.0));
        div().absolute().top_0().left_0().child(
            deferred(
                anchored()
                    .anchor(Corner::BottomLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .offset(point(px(0.0), px(-6.0)))
                    .child(
                        div()
                            .w(popup_width)
                            .occlude()
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            .child(self.at_popup.clone()),
                    ),
            )
            .with_priority(2),
        )
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);

        let (model_id, thinking, provider_ready, policy_mode, is_busy, attachments) = {
            let state = self.session.read(cx);
            (
                state.model.model_id.clone(),
                state.model.thinking.clone(),
                state.model.provider_ready,
                state.model.policy_mode,
                state.model.is_busy,
                state.attachments.clone(),
            )
        };

        let editor_focused = self.editor.read(cx).focus_handle().is_focused(window);
        let has_text = !self.editor.read(cx).text().trim().is_empty();
        let can_send = has_text || !attachments.is_empty();
        let popup_open =
            !self.context_open && !self.is_policy_menu_open() && self.at_popup.read(cx).is_open();

        let drop_border = theme.accent;
        let drop_bg = theme.accent_subtle;

        let mut card = chrome::card_shell(&theme)
            .id("composer-drop-zone")
            .rounded(px(18.))
            .w_full()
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
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .child(
                        div()
                            .mt(px(3.0))
                            .flex_shrink_0()
                            .child(icons::icon_sm(IconName::ChevronRight, theme.accent)),
                    )
                    .child(div().flex_1().min_w_0().child(self.editor.clone())),
            )
            .child(self.render_bottom_bar(
                window,
                &model_id,
                &thinking,
                provider_ready,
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
            anchor = anchor.child(self.render_at_popup_overlay(window));
        }

        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .px(MedalTheme::space_4())
            .pt(MedalTheme::space_2())
            .pb(MedalTheme::space_3())
            .child(anchor.child(card).child(self.render_status(&theme, cx)))
    }
}

fn context_ring(used: u8, track: gpui::Hsla, accent: gpui::Hsla) -> impl IntoElement {
    const SEGMENTS: u8 = 36;
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let center = bounds.center();
            for (percent, color) in [(100_u8, track), (used.min(100), accent)] {
                if percent == 0 {
                    continue;
                }
                let mut path = gpui::PathBuilder::stroke(px(2.));
                path.move_to(center + point(px(0.), px(-6.)));
                if percent >= 100 {
                    for step in 1..SEGMENTS {
                        let angle = std::f32::consts::TAU * f32::from(step) / f32::from(SEGMENTS);
                        path.line_to(center + point(px(6. * angle.sin()), px(-6. * angle.cos())));
                    }
                    path.close();
                } else {
                    let steps = ((u16::from(percent) * u16::from(SEGMENTS)).div_ceil(100))
                        .max(1)
                        .min(u16::from(SEGMENTS));
                    for step in 1..=steps {
                        let frac =
                            (f32::from(percent) / 100.0) * (f32::from(step) / f32::from(steps));
                        let angle = std::f32::consts::TAU * frac;
                        path.line_to(center + point(px(6. * angle.sin()), px(-6. * angle.cos())));
                    }
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            }
        },
    )
    .size(px(16.))
    .flex_shrink_0()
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
            if mime_type.as_deref() == Some("inode/directory") {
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
        session.read_with(vcx, |s, _| assert_eq!(s.attachments, Vec::new()));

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
    #[gpui::test]
    fn permission_menu_keys_preserve_the_draft_and_escape_dismisses(cx: &mut TestAppContext) {
        let ComposerTestFixture {
            composer,
            events,
            vcx,
            ..
        } = setup_composer_fixture(Path::new("/tmp/project"), Some("draft"), None, cx);
        let button = vcx.debug_bounds("composer-mode").unwrap();
        vcx.simulate_click(button.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SelectPolicyMode(PolicyMode::AutoEdit)]
        ));
        assert!(!composer.read_with(vcx, |v, _| v.is_policy_menu_open()));
        vcx.simulate_click(button.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_keystrokes("up escape");
        vcx.run_until_parked();
        composer.read_with(vcx, |v, cx| {
            assert!(!v.is_policy_menu_open());
            assert_eq!(v.editor().read(cx).text(), "draft");
        });
        assert_eq!(events.borrow().len(), 1);
    }

    #[gpui::test]
    fn context_panel_compaction_respects_busy_session(cx: &mut TestAppContext) {
        let session_a =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/a"), cx));
        let session_b =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/b"), cx));

        let composer = cx.new(|cx| ComposerView::new(session_a.clone(), None, cx));
        let emitted: Rc<RefCell<Vec<ComposerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);

        let _sub = cx.update(|cx| {
            cx.subscribe(&composer, move |_entity, event: &ComposerEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            // Enter compaction focus text and trigger compact while idle.
            let editor = composer.read(cx).compact_editor().clone();
            editor.update(cx, |ed, cx| ed.set_text("  preserve API types  ", cx));
            composer.update(cx, ComposerView::trigger_compact);
            assert_eq!(editor.read(cx).text(), "");
        });

        {
            let events = emitted.borrow();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                ComposerEvent::SendCommand(UiCommand::Compact {
                    instructions: Some(text),
                }) if text == "preserve API types"
            ));
        }

        // While busy, trigger_compact must be a no-op and preserve input text.
        cx.update(|cx| {
            session_b.update(cx, |vm, cx| {
                vm.model.is_busy = true;
                cx.notify();
            });
            composer.update(cx, |view, cx| view.set_session(session_b.clone(), None, cx));
            let editor = composer.read(cx).compact_editor().clone();
            editor.update(cx, |ed, cx| ed.set_text("wait until idle", cx));
            composer.update(cx, ComposerView::trigger_compact);
            assert_eq!(editor.read(cx).text(), "wait until idle");
        });

        assert_eq!(emitted.borrow().len(), 1);
    }

    #[gpui::test]
    fn enter_does_not_submit_while_at_popup_is_indexing_and_attach_paths_runs_async(
        cx: &mut TestAppContext,
    ) {
        let dir = tempdir().expect("create tempdir");
        let note = dir.path().join("notes.rs");
        std::fs::write(&note, "fn main() {}\n").expect("write note");

        let ComposerTestFixture {
            session,
            composer,
            events,
            vcx,
        } = setup_composer_fixture(dir.path(), Some("inspect @not"), None, cx);

        // Simulate `@` popup open in indexing state (no matches yet).
        composer.update(vcx, |view, cx| {
            let span =
                detect_at_mention("inspect @not", "inspect @not".len()).expect("detect @ mention");
            view.at_popup.update(cx, |popup, cx| {
                popup.set_matches(Some(span), Vec::new(), true);
                cx.notify();
            });
        });
        vcx.run_until_parked();

        assert!(composer.read_with(vcx, |v, cx| {
            v.at_popup.read(cx).is_open() && !v.at_popup.read(cx).has_selection()
        }));

        // Pressing Enter while indexing must NOT submit the incomplete `@not` draft.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(events.borrow().is_empty());
        assert_eq!(
            composer.read_with(vcx, |v, cx| v.editor().read(cx).text().to_owned()),
            "inspect @not"
        );

        // Attaching paths runs classification on the background executor and deduplicates.
        composer.update(vcx, |view, cx| {
            view.attach_paths(std::slice::from_ref(&note), cx);
        });
        vcx.run_until_parked();
        session.read_with(vcx, |vm, _| {
            assert_eq!(vm.attachments.len(), 1);
            assert_eq!(vm.attachments[0].display_label(), "notes.rs");
        });

        // Re-attaching the same path does not duplicate the staged attachment.
        composer.update(vcx, |view, cx| {
            view.attach_paths(std::slice::from_ref(&note), cx);
        });
        vcx.run_until_parked();
        session.read_with(vcx, |vm, _| {
            assert_eq!(vm.attachments.len(), 1);
        });
    }
}
