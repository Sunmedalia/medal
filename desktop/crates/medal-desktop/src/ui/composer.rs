//! Sleek multiline chat composer — single home for Model, Effort, Policy, attachments,
//! `@path` autocomplete, clipboard image paste, and Finder drag-and-drop.

use std::collections::HashSet;
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Corner, Deferred, Div, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, ParentElement as _, Render, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, anchored, deferred, div,
    point, px,
};
use medal_protocol::{PolicyMode, ThinkingConfig};
use medal_tools::multimodal::{
    MAX_IMAGE_BYTES, MAX_IPYNB_BYTES, MAX_PDF_INLINE_BYTES, detect_image_mime,
};

use crate::runtime::protocol::{
    AttachmentDraft, CatalogModelChoice, ClipboardImageData, UiCommand,
};
use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::types::ActiveModal;
use crate::state::{AppState, SessionViewModel};
use crate::theme::MedalTheme;
use crate::ui::at_popup::{AtMentionSelection, AtPopupEvent, AtPopupView, detect_at_mention};
use crate::ui::modals::model_picker::{ThinkingEffortChoice, format_context_window};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, TextEditorMode, chrome,
};
use crate::ui::titlebar::{
    format_effort_label, policy_mode_description, policy_mode_label, policy_mode_tone,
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
    /// Pick a new workspace folder.
    OpenProject,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum BranchMenuMode {
    #[default]
    Closed,
    List,
    Create,
}

/// Compact snapshot of [`SessionViewModel`] domains that affect [`ComposerView`] rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Flat render fingerprint compared by value, not state.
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
    branch_pending: bool,
    has_branch_error: bool,
    has_config_error: bool,
    config_error_seq: u64,
    /// Git-domain revision, tracked only while the branch popover is open so background
    /// overview refreshes do not repaint a closed composer.
    git_rev: u64,
}

impl ComposerSessionSnapshot {
    fn capture(vm: &SessionViewModel, branch_menu_open: bool) -> Self {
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
            branch_pending: vm.model.branch_pending,
            has_branch_error: vm.model.branch_error.is_some(),
            has_config_error: vm.model.config_error.is_some(),
            config_error_seq: vm.model.config_error_seq,
            git_rev: if branch_menu_open { revs.git } else { 0 },
        }
    }
}

const fn effort_choice_description(choice: ThinkingEffortChoice) -> &'static str {
    match choice {
        ThinkingEffortChoice::Off => "Disable extended thinking",
        ThinkingEffortChoice::Low => "Light, fast reasoning",
        ThinkingEffortChoice::Medium => "Balanced reasoning depth",
        ThinkingEffortChoice::High => "Deep multi-step reasoning",
        ThinkingEffortChoice::XHigh => "Extra-high architectural depth",
        ThinkingEffortChoice::Max => "Maximum reasoning depth",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnabledModelOption {
    qualified_id: String,
    provider_id: String,
    model_id: String,
    short_name: String,
    context_window: Option<u64>,
    auth_ready: bool,
    is_active: bool,
}

/// Multiline composer card with embedded [`TextEditor`], `@path` popup, staged attachments strip,
/// interactive Model, Effort & Policy controls, drag-and-drop, and Send / Steer / Stop actions.
pub struct ComposerView {
    app_state: Entity<AppState>,
    session: Entity<SessionViewModel>,
    workspace_index: Option<WorkspaceIndexHandle>,
    editor: Entity<TextEditor>,
    at_popup: Entity<AtPopupView>,
    pub(super) context_open: bool,
    compact_input: Entity<TextEditor>,
    _compact_subscription: Subscription,
    branch_menu: BranchMenuMode,
    branch_switch_requested: bool,
    branch_input: Entity<TextEditor>,
    _branch_subscription: Subscription,
    policy_cursor: Option<PolicyMode>,
    model_menu_cursor: Option<usize>,
    model_menu_scroll: ScrollHandle,
    effort_menu_cursor: Option<ThinkingEffortChoice>,
    inline_error: Option<String>,
    last_seen_config_error_seq: u64,
    dismissed_mention: Option<(usize, String)>,
    observed_snapshot: ComposerSessionSnapshot,
    observed_enabled_models: Vec<String>,
    observed_catalog: Arc<Vec<CatalogModelChoice>>,
    _app_subscription: Subscription,
    session_subscription: Subscription,
    _editor_subscription: Subscription,
    _at_popup_subscription: Subscription,
}

impl fmt::Debug for ComposerView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComposerView")
            .field("has_workspace_index", &self.workspace_index.is_some())
            .field("policy_menu_open", &self.policy_cursor.is_some())
            .field("model_menu_open", &self.model_menu_cursor.is_some())
            .field("effort_menu_open", &self.effort_menu_cursor.is_some())
            .field("branch_menu", &self.branch_menu)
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
    /// Construct a [`ComposerView`] bound to `app_state`, `session`, and an optional
    /// [`WorkspaceIndexHandle`].
    #[allow(clippy::too_many_lines)]
    pub fn new(
        app_state: Entity<AppState>,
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

        let (observed_enabled_models, observed_catalog) = {
            let state = app_state.read(cx);
            (
                state.preferences.enabled_models.clone(),
                Arc::clone(&state.catalog_models),
            )
        };
        let app_subscription = cx.observe(&app_state, |this, state, cx| {
            let st = state.read(cx);
            let enabled_changed = st.preferences.enabled_models != this.observed_enabled_models;
            let catalog_changed = this.is_model_menu_open()
                && !Arc::ptr_eq(&st.catalog_models, &this.observed_catalog);
            if enabled_changed {
                this.observed_enabled_models
                    .clone_from(&st.preferences.enabled_models);
            }
            if catalog_changed {
                this.observed_catalog = Arc::clone(&st.catalog_models);
            }
            if enabled_changed || catalog_changed {
                cx.notify();
            }
        });

        let session_subscription = Self::observe_session(&session, cx);
        let observed_snapshot = ComposerSessionSnapshot::capture(session.read(cx), false);
        let last_seen_config_error_seq = observed_snapshot.config_error_seq;

        let compact_input =
            cx.new(|cx| TextEditor::single_line("Optional focus instructions…", cx));
        let compact_sub = cx.subscribe(&compact_input, |this, _, event, cx| match event {
            TextEditorEvent::Submit => this.trigger_compact(cx),
            TextEditorEvent::Cancel => {
                let _ = this.close_context(cx);
            }
            _ => {}
        });
        let branch_input = cx.new(|cx| TextEditor::single_line("Search or create branch…", cx));
        let branch_sub = cx.subscribe(&branch_input, |this, input, event, cx| match event {
            TextEditorEvent::Change(_) => {
                if this.session.read(cx).model.branch_error.is_some() {
                    this.session.update(cx, |vm, cx| {
                        vm.model.branch_error = None;
                        vm.model.revisions.bump_git();
                        cx.notify();
                    });
                }
                cx.notify();
            }
            TextEditorEvent::Submit => {
                let name = input.read(cx).text().trim().to_owned();
                this.submit_branch_input(&name, cx);
            }
            TextEditorEvent::Cancel => {
                if this.branch_menu == BranchMenuMode::Create {
                    input.update(cx, TextEditor::clear);
                    this.exit_branch_create_mode(cx);
                } else {
                    this.close_branch(cx);
                }
            }
            _ => {}
        });
        let mut view = Self {
            app_state,
            context_open: false,
            compact_input,
            _compact_subscription: compact_sub,
            branch_menu: BranchMenuMode::Closed,
            branch_switch_requested: false,
            branch_input,
            _branch_subscription: branch_sub,
            session,
            workspace_index,
            editor,
            at_popup,
            policy_cursor: None,
            model_menu_cursor: None,
            model_menu_scroll: ScrollHandle::new(),
            effort_menu_cursor: None,
            inline_error: None,
            last_seen_config_error_seq,
            dismissed_mention: None,
            observed_snapshot,
            observed_enabled_models,
            observed_catalog,
            _app_subscription: app_subscription,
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
        self.close_branch(cx);
        self.branch_switch_requested = false;
        self.compact_input.update(cx, TextEditor::clear);
        self.session = session;
        self.workspace_index = workspace_index;
        self.policy_cursor = None;
        self.model_menu_cursor = None;
        self.effort_menu_cursor = None;
        self.inline_error = None;
        self.dismissed_mention = None;
        self.observed_snapshot = ComposerSessionSnapshot::capture(self.session.read(cx), false);
        self.last_seen_config_error_seq = self.observed_snapshot.config_error_seq;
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
    pub(crate) fn branch_editor(&self) -> &Entity<TextEditor> {
        &self.branch_input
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
    pub(crate) fn is_branch_menu_open(&self) -> bool {
        self.branch_menu != BranchMenuMode::Closed
    }
    pub(crate) fn close_branch(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.is_branch_menu_open();
        self.branch_menu = BranchMenuMode::Closed;
        self.branch_input.update(cx, |ed, cx| {
            ed.clear(cx);
            ed.set_placeholder("Search or create branch…", cx);
        });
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

    /// Insert a formatted `@relative/path ` reference into the composer editor and focus it.
    pub fn insert_at_reference(
        &mut self,
        relative_path: &str,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if relative_path.is_empty() {
            return;
        }
        let mut snippet = crate::ui::at_popup::format_at_replacement(relative_path, is_dir);
        let needs_leading_space = {
            let ed = self.editor.read(cx);
            let insert_start = ed.selected_byte_range().start.min(ed.text().len());
            ed.text()
                .get(..insert_start)
                .and_then(|prefix| prefix.chars().next_back())
                .is_some_and(|ch| !ch.is_whitespace())
        };
        if needs_leading_space {
            snippet.insert(0, ' ');
        }
        self.close_all_popovers(cx);
        self.dismissed_mention = None;
        self.editor.update(cx, |editor, cx| {
            editor.insert_text(&snippet, cx);
            editor.focus(window, cx);
        });
        self.refresh_at_popup(cx);
        cx.notify();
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

    /// Whether the anchored upward model selector menu is currently open.
    pub const fn is_model_menu_open(&self) -> bool {
        self.model_menu_cursor.is_some()
    }

    /// Dismiss the anchored upward model selector menu if open.
    pub fn close_model_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if self.model_menu_cursor.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Whether the anchored upward thinking-effort selector menu is currently open.
    pub const fn is_effort_menu_open(&self) -> bool {
        self.effort_menu_cursor.is_some()
    }

    /// Dismiss the anchored upward thinking-effort selector menu if open.
    pub fn close_effort_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if self.effort_menu_cursor.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    fn close_all_popovers(&mut self, cx: &mut Context<Self>) {
        self.policy_cursor = None;
        self.model_menu_cursor = None;
        self.effort_menu_cursor = None;
        let _ = self.close_context(cx);
        let _ = self.close_branch(cx);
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
            let (next, branch_pending, has_branch_error, fresh_config_error) = {
                let vm = session.read(cx);
                let next = ComposerSessionSnapshot::capture(vm, this.is_branch_menu_open());
                let fresh_err = (next.config_error_seq != this.last_seen_config_error_seq)
                    .then(|| vm.model.config_error.clone())
                    .flatten();
                (
                    next,
                    vm.model.branch_pending,
                    vm.model.branch_error.is_some(),
                    fresh_err,
                )
            };
            if this.branch_switch_requested && !branch_pending {
                this.branch_switch_requested = false;
                if !has_branch_error {
                    this.close_branch(cx);
                }
            }
            let mut error_changed = false;
            if next.config_error_seq != this.last_seen_config_error_seq {
                this.last_seen_config_error_seq = next.config_error_seq;
                let config_modal_open = matches!(
                    this.app_state.read(cx).active_modal,
                    Some(ActiveModal::Settings | ActiveModal::Auth { .. })
                );
                if !config_modal_open {
                    this.inline_error = fresh_config_error;
                    error_changed = true;
                }
            } else if !next.has_config_error && this.inline_error.is_some() {
                this.inline_error = None;
                error_changed = true;
            }
            if next != this.observed_snapshot || error_changed {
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
            self.close_all_popovers(cx);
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

        self.close_all_popovers(cx);
        self.inline_error = None;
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
        if self.model_menu_cursor.take().is_some() {
            cx.notify();
            return;
        }
        if self.effort_menu_cursor.take().is_some() {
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
            self.model_menu_cursor = None;
            self.effort_menu_cursor = None;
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
    #[allow(clippy::too_many_lines)]
    fn on_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.context_open || self.is_branch_menu_open() || self.editor.read(cx).is_composing() {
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
        if let Some(cursor) = self.model_menu_cursor {
            let options = self.resolve_enabled_model_options(cx);
            let len = options.len();
            match event.keystroke.key.as_str() {
                "up" if len > 0 => {
                    let idx = cursor.min(len - 1);
                    let next_idx = (idx + len - 1) % len;
                    self.model_menu_cursor = Some(next_idx);
                    self.model_menu_scroll.scroll_to_item(next_idx);
                }
                "down" if len > 0 => {
                    let idx = cursor.min(len - 1);
                    let next_idx = (idx + 1) % len;
                    self.model_menu_cursor = Some(next_idx);
                    self.model_menu_scroll.scroll_to_item(next_idx);
                }
                "enter" => {
                    self.model_menu_cursor = None;
                    self.inline_error = None;
                    if let Some(opt) = options.get(cursor.min(len.saturating_sub(1))) {
                        if !opt.is_active {
                            cx.emit(ComposerEvent::SendCommand(UiCommand::SwitchModel {
                                model: opt.qualified_id.clone(),
                            }));
                        }
                    } else {
                        cx.emit(ComposerEvent::OpenModelsSettings);
                    }
                }
                "escape" => self.model_menu_cursor = None,
                _ => {
                    let _ = self.close_model_menu(cx);
                    return;
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(cursor) = self.effort_menu_cursor {
            let choices = ThinkingEffortChoice::ALL;
            let index = choices
                .iter()
                .position(|c| *c == cursor)
                .unwrap_or_default();
            match event.keystroke.key.as_str() {
                "up" => {
                    self.effort_menu_cursor =
                        Some(choices[(index + choices.len() - 1) % choices.len()]);
                }
                "down" => {
                    self.effort_menu_cursor = Some(choices[(index + 1) % choices.len()]);
                }
                "enter" => {
                    self.effort_menu_cursor = None;
                    self.inline_error = None;
                    let target = cursor.to_config();
                    if self.session.read(cx).model.thinking != target {
                        cx.emit(ComposerEvent::SendCommand(UiCommand::SetThinking {
                            thinking: target,
                        }));
                    }
                }
                "escape" => self.effort_menu_cursor = None,
                _ => {
                    let _ = self.close_effort_menu(cx);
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

    fn resolve_enabled_model_options(&self, cx: &App) -> Vec<EnabledModelOption> {
        let app_state = self.app_state.read(cx);
        let enabled = &app_state.preferences.enabled_models;
        if enabled.is_empty() {
            return Vec::new();
        }
        let catalog: &[CatalogModelChoice] = if app_state.catalog_models.is_empty() {
            &self.session.read(cx).model.catalog_models
        } else {
            &app_state.catalog_models
        };
        let session_model = &self.session.read(cx).model;
        let active_provider = session_model.provider_id.as_str();
        let active_model = session_model.model_id.as_str();

        let mut options = Vec::with_capacity(enabled.len());
        for qualified_id in enabled {
            if let Some(choice) = catalog
                .iter()
                .find(|c| c.qualified_id() == qualified_id.as_str())
            {
                let short_name = choice
                    .model_id
                    .rsplit('/')
                    .next()
                    .unwrap_or(&choice.model_id)
                    .to_owned();
                let is_active = active_model == choice.model_id
                    && (active_provider.is_empty() || active_provider == choice.provider_id);
                options.push(EnabledModelOption {
                    qualified_id: qualified_id.clone(),
                    provider_id: choice.provider_id.clone(),
                    model_id: choice.model_id.clone(),
                    short_name,
                    context_window: (choice.context_window > 0).then_some(choice.context_window),
                    auth_ready: choice.auth_ready,
                    is_active,
                });
            } else {
                let (provider_id, model_id) = qualified_id
                    .split_once('/')
                    .unwrap_or(("custom", qualified_id.as_str()));
                let short_name = model_id.rsplit('/').next().unwrap_or(model_id).to_owned();
                let is_active = (active_model == model_id
                    && (active_provider.is_empty() || active_provider == provider_id))
                    || active_model == qualified_id.as_str();
                options.push(EnabledModelOption {
                    qualified_id: qualified_id.clone(),
                    provider_id: provider_id.to_owned(),
                    model_id: model_id.to_owned(),
                    short_name,
                    context_window: None,
                    auth_ready: true,
                    is_active,
                });
            }
        }
        options
    }

    fn render_model_control(
        &self,
        model_id: &str,
        provider_ready: bool,
        window: &Window,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let open = self.is_model_menu_open();
        let label = if provider_ready {
            let trimmed = model_id.trim();
            if trimmed.is_empty() {
                "Select model".to_owned()
            } else {
                let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
                truncate_label(name, 24)
            }
        } else {
            "Configure model".to_owned()
        };
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;

        let trigger = div()
            .id("composer-model-pill")
            .debug_selector(|| "composer-model".into())
            .flex()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(px(3.0))
            .h(px(28.))
            .px(px(5.0))
            .rounded(px(8.))
            .when(open, |el| el.bg(theme.bg_surface_hover))
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_primary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    // Use render-time `open` because `on_mouse_down_out` runs in Capture phase
                    // before this Bubble listener and already closed the popover.
                    this.close_all_popovers(cx);
                    let options = this.resolve_enabled_model_options(cx);
                    if !provider_ready && !options.iter().any(|opt| opt.auth_ready) {
                        cx.emit(ComposerEvent::OpenModelsSettings);
                        cx.notify();
                        return;
                    }
                    this.focus_editor(window, cx);
                    if !open {
                        let initial_idx = options.iter().position(|opt| opt.is_active).unwrap_or(0);
                        this.model_menu_cursor = Some(initial_idx);
                        this.model_menu_scroll.scroll_to_item(initial_idx);
                        if this.app_state.read(cx).catalog_models.is_empty() {
                            cx.emit(ComposerEvent::SendCommand(UiCommand::RefreshCatalog));
                        }
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(label),
            )
            .child(chrome::toolbar_icon(
                chrome::ToolbarIcon::Chevron(open),
                theme.text_secondary,
            ));

        div()
            .relative()
            .flex()
            .min_w_0()
            .child(trigger)
            .children(self.model_menu_cursor.map(|cursor| {
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .child(self.render_model_popover(cursor, window, theme, cx))
            }))
    }

    #[allow(clippy::too_many_lines)]
    fn render_model_popover(
        &self,
        cursor: usize,
        window: &Window,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Deferred {
        let size = window.viewport_size();
        let options = self.resolve_enabled_model_options(cx);
        let max_list_h = px(260.).min((size.height - px(180.)).max(px(100.)));
        let hover = theme.bg_surface_hover;

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(9.))
            .h(px(26.))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(div().font_weight(FontWeight::MEDIUM).child("Models"))
            .child(
                div()
                    .id("composer-model-manage")
                    .debug_selector(|| "model-menu-manage".into())
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let _ = this.close_model_menu(cx);
                        cx.emit(ComposerEvent::OpenModelsSettings);
                    }))
                    .child("Settings…"),
            );

        let mut menu = chrome::card_shell(theme)
            .id("composer-model-popover")
            .occlude()
            .debug_selector(|| "model-menu".into())
            .w(px(300.).min(size.width - px(32.)))
            .p(px(5.))
            .rounded(px(13.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                let _ = this.close_model_menu(cx);
            }))
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(header);

        if options.is_empty() {
            menu = menu.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .px(px(9.))
                    .py(px(10.))
                    .child(
                        div()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_primary)
                            .child("No models enabled"),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child("Enable models in Settings → Models to show them here."),
                    )
                    .child(
                        chrome::button(
                            "composer-model-open-settings",
                            "Open Model Settings",
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            theme,
                        )
                        .debug_selector(|| "model-menu-open-settings".into())
                        .w_full()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            let _ = this.close_model_menu(cx);
                            cx.emit(ComposerEvent::OpenModelsSettings);
                        })),
                    ),
            );
        } else {
            let clamped_cursor = cursor.min(options.len() - 1);
            let mut list = div()
                .id("composer-model-list")
                .track_scroll(&self.model_menu_scroll)
                .w_full()
                .max_h(max_list_h)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(1.));

            for (idx, opt) in options.into_iter().enumerate() {
                let selected = opt.is_active;
                let auth_ready = opt.auth_ready;
                let highlighted = idx == clamped_cursor;
                let spec = opt.qualified_id.clone();
                let selector_spec = opt.qualified_id;
                let sub = match opt.context_window {
                    Some(ctx) => format!("{} · {}", opt.provider_id, format_context_window(ctx)),
                    None => opt.provider_id,
                };
                list = list.child(
                    div()
                        .id(("composer-model-opt", idx))
                        .debug_selector(move || format!("model-opt-{selector_spec}"))
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(6.))
                        .rounded(px(8.))
                        .cursor_pointer()
                        .when(highlighted && !selected, |row| row.bg(hover))
                        .when(selected, |row| row.bg(theme.bg_surface_active))
                        .hover(move |s| s.bg(hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let _ = this.close_model_menu(cx);
                            this.inline_error = None;
                            this.focus_editor(window, cx);
                            if !selected {
                                cx.emit(ComposerEvent::SendCommand(UiCommand::SwitchModel {
                                    model: spec.clone(),
                                }));
                            }
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .w_full()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(MedalTheme::text_sm())
                                        .line_height(px(15.))
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(theme.text_primary)
                                        .child(opt.short_name),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(MedalTheme::text_xs())
                                        .line_height(px(14.))
                                        .text_color(theme.text_muted)
                                        .child(sub),
                                ),
                        )
                        .when(!auth_ready && !selected, |row| {
                            row.child(chrome::badge("No key", BadgeTone::Neutral, theme))
                        })
                        .when(selected, |row| {
                            row.child(chrome::toolbar_icon(
                                chrome::ToolbarIcon::Check,
                                theme.text_primary,
                            ))
                        }),
                );
            }
            menu = menu.child(list);
        }

        deferred(
            anchored()
                .anchor(Corner::BottomRight)
                .snap_to_window_with_margin(px(8.))
                .offset(point(px(0.), px(-6.)))
                .child(menu),
        )
        .with_priority(2)
    }

    fn render_effort_control(
        &self,
        thinking: &ThinkingConfig,
        window: &Window,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let open = self.is_effort_menu_open();
        let active = ThinkingEffortChoice::from_config(thinking);
        let label = format_effort_label(thinking);
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let text_color = if thinking.is_enabled() {
            theme.text_primary
        } else {
            theme.text_secondary
        };

        let trigger = div()
            .id("composer-effort-pill")
            .debug_selector(|| "composer-effort".into())
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(2.0))
            .h(px(28.))
            .px(px(5.0))
            .rounded(px(8.))
            .when(open, |el| el.bg(theme.bg_surface_hover))
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(text_color)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(theme.text_primary))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    // Use render-time `open` because `on_mouse_down_out` runs in Capture phase
                    // before this Bubble listener and already closed the popover.
                    this.close_all_popovers(cx);
                    this.focus_editor(window, cx);
                    if !open {
                        this.effort_menu_cursor = Some(active);
                    }
                    cx.notify();
                }),
            )
            .child(label)
            .child(chrome::toolbar_icon(
                chrome::ToolbarIcon::Chevron(open),
                theme.text_secondary,
            ));

        div()
            .relative()
            .flex_shrink_0()
            .child(trigger)
            .children(self.effort_menu_cursor.map(|cursor| {
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .child(Self::render_effort_popover(
                        active, cursor, window, theme, cx,
                    ))
            }))
    }

    #[allow(clippy::too_many_lines)]
    fn render_effort_popover(
        active: ThinkingEffortChoice,
        cursor: ThinkingEffortChoice,
        window: &Window,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Deferred {
        let size = window.viewport_size();
        let mut menu = chrome::card_shell(theme)
            .id("composer-effort-popover")
            .occlude()
            .debug_selector(|| "effort-menu".into())
            .w(px(236.).min(size.width - px(32.)))
            .p(px(5.))
            .rounded(px(13.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                let _ = this.close_effort_menu(cx);
            }))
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
                            .child("Thinking effort"),
                    ),
            );

        for choice in ThinkingEffortChoice::ALL {
            let row_id = SharedString::from(format!("composer-effort-opt-{}", choice.label()));
            let hover = theme.bg_surface_hover;
            let selected = choice == active;
            menu = menu.child(
                div()
                    .id(row_id)
                    .debug_selector(move || format!("effort-{}", choice.label()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(9.))
                    .py(px(5.))
                    .gap(px(4.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .when(choice == cursor && !selected, |row| row.bg(hover))
                    .when(selected, |row| row.bg(theme.bg_surface_active))
                    .hover(move |s| s.bg(hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let _ = this.close_effort_menu(cx);
                        this.inline_error = None;
                        this.focus_editor(window, cx);
                        let target = choice.to_config();
                        if this.session.read(cx).model.thinking != target {
                            cx.emit(ComposerEvent::SendCommand(UiCommand::SetThinking {
                                thinking: target,
                            }));
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .gap(px(1.))
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(MedalTheme::text_sm())
                                    .line_height(px(15.))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(theme.text_primary)
                                    .child(choice.label()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(MedalTheme::text_xs())
                                    .line_height(px(14.))
                                    .text_color(theme.text_muted)
                                    .child(effort_choice_description(choice)),
                            ),
                    )
                    .when(selected, |row| {
                        row.child(chrome::toolbar_icon(
                            chrome::ToolbarIcon::Check,
                            theme.text_primary,
                        ))
                    }),
            );
        }

        deferred(
            anchored()
                .anchor(Corner::BottomRight)
                .snap_to_window_with_margin(px(8.))
                .offset(point(px(0.), px(-6.)))
                .child(menu),
        )
        .with_priority(2)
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
            .gap(px(4.))
            .h(px(28.))
            .px(px(5.))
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
                    this.close_all_popovers(cx);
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
            let max_h = px(680.).min((size.height - px(100.)).max(px(220.)));
            let content = render_context_tab(self, max_h, theme, cx);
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
                            .w(px(420.).min(size.width - px(32.)))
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
            self.close_all_popovers(cx);
            self.context_open = true;
            cx.emit(ComposerEvent::SendCommand(UiCommand::RefreshStatus));
            cx.notify();
        }
    }

    fn toggle_branch(&mut self, was_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if was_open {
            self.close_branch(cx);
            self.focus_editor(window, cx);
        } else {
            self.close_all_popovers(cx);
            self.branch_menu = BranchMenuMode::List;
            self.branch_input.update(cx, |ed, cx| {
                ed.clear(cx);
                ed.set_placeholder("Search or create branch…", cx);
                ed.focus(window, cx);
            });
            if self.session.read(cx).model.branch_error.is_some() {
                self.session.update(cx, |vm, cx| {
                    vm.model.branch_error = None;
                    vm.model.revisions.bump_git();
                    cx.notify();
                });
            }
            cx.emit(ComposerEvent::SendCommand(UiCommand::RefreshGitOverview));
            cx.notify();
        }
    }

    fn enter_branch_create_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.branch_menu = BranchMenuMode::Create;
        self.branch_input.update(cx, |ed, cx| {
            ed.set_placeholder("New branch name…", cx);
            ed.focus(window, cx);
        });
        cx.notify();
    }

    fn exit_branch_create_mode(&mut self, cx: &mut Context<Self>) {
        self.branch_menu = BranchMenuMode::List;
        self.branch_input.update(cx, |ed, cx| {
            ed.set_placeholder("Search or create branch…", cx);
        });
        cx.notify();
    }

    fn submit_branch_input(&mut self, name: &str, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let exists = {
            let model = &self.session.read(cx).model;
            model.git_overview.as_ref().is_some_and(|ov| {
                ov.branches.iter().any(|b| b == trimmed) || ov.branch.as_deref() == Some(trimmed)
            })
        };
        if self.branch_menu == BranchMenuMode::Create {
            if exists {
                self.session.update(cx, |vm, cx| {
                    vm.model.branch_error = Some(format!("Branch '{trimmed}' already exists."));
                    vm.model.revisions.bump_git();
                    cx.notify();
                });
                return;
            }
            self.switch_branch(trimmed, true, cx);
        } else if exists {
            self.switch_branch(trimmed, false, cx);
        } else {
            self.switch_branch(trimmed, true, cx);
        }
    }

    fn switch_branch(&mut self, name: &str, create: bool, cx: &mut Context<Self>) {
        let name = name.trim().to_owned();
        let (can_proceed, already_current) = {
            let model = &self.session.read(cx).model;
            let Some(overview) = &model.git_overview else {
                return;
            };
            let is_current = overview.branch.as_ref() == Some(&name);
            let exists = overview.branches.contains(&name);
            let ok = !model.is_busy
                && !model.branch_pending
                && !model.git_action_pending
                && !name.is_empty()
                && !is_current
                && (exists != create);
            (ok, is_current)
        };
        if already_current && !create {
            self.close_branch(cx);
            return;
        }
        if !can_proceed {
            return;
        }
        self.branch_switch_requested = true;
        self.session.update(cx, |vm, cx| {
            vm.model.branch_pending = true;
            vm.model.branch_error = None;
            vm.model.revisions.bump_git();
            cx.notify();
        });
        cx.emit(ComposerEvent::SendCommand(UiCommand::SwitchGitBranch {
            name,
            create,
        }));
    }

    fn render_branch_control(
        &self,
        branch: &str,
        window: &Window,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let hover = theme.bg_surface_hover;
        let was_open = self.is_branch_menu_open();
        let trigger = div()
            .id("composer-branch")
            .debug_selector(|| "composer-branch".into())
            .flex()
            .min_w_0()
            .items_center()
            .gap(px(6.))
            .h(px(24.))
            .px(px(7.))
            .rounded(px(6.))
            .when(was_open, |s| s.bg(hover).text_color(theme.text_primary))
            .cursor_pointer()
            .hover(move |s| s.bg(hover).text_color(theme.text_primary))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_branch(was_open, window, cx);
                }),
            )
            .child(icons::icon_sm(IconName::GitBranch, theme.text_muted))
            .child(div().min_w_0().truncate().child(branch.to_owned()))
            .child(chrome::toolbar_icon(
                chrome::ToolbarIcon::Chevron(was_open),
                theme.text_muted,
            ));

        let popup = self.branch_popup(window, theme, cx);
        div()
            .relative()
            .flex()
            .min_w_0()
            .child(trigger)
            .child(div().absolute().left_0().top_0().children(popup))
    }

    fn branch_popup(
        &self,
        window: &Window,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Option<Deferred> {
        self.is_branch_menu_open().then(|| {
            let size = window.viewport_size();
            let content = self.render_branch_popover_content(size.height, theme, cx);
            deferred(
                anchored()
                    .anchor(Corner::BottomLeft)
                    .snap_to_window_with_margin(px(8.))
                    .offset(point(px(0.), px(-6.)))
                    .child(
                        chrome::card_shell(theme)
                            .id("branch-popover")
                            .debug_selector(|| "branch-popover".into())
                            .occlude()
                            .w(px(292.).min(size.width - px(32.)))
                            .p(px(8.))
                            .rounded(px(13.))
                            .gap(px(6.))
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.close_branch(cx);
                            }))
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            .child(content),
                    ),
            )
            .with_priority(2)
        })
    }

    fn render_branch_popover_content(
        &self,
        viewport_height: gpui::Pixels,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let (overview, fallback_branch, is_busy, branch_pending, git_action_pending, branch_error) = {
            let model = &self.session.read(cx).model;
            (
                model.git_overview.clone(),
                model.git_branch.clone(),
                model.is_busy,
                model.branch_pending,
                model.git_action_pending,
                model.branch_error.clone(),
            )
        };
        let creating = self.branch_menu == BranchMenuMode::Create;
        let typed = self.branch_input.read(cx).text().trim().to_owned();
        let disabled = branch_pending || is_busy || git_action_pending;
        let is_git_repo = overview.as_ref().is_some_and(|ov| ov.is_git_repo);
        let name_exists = overview
            .as_ref()
            .is_some_and(|ov| ov.branches.contains(&typed) || ov.branch.as_ref() == Some(&typed));
        let can_create_typed = !disabled && is_git_repo && !typed.is_empty() && !name_exists;

        let header = Self::render_branch_popover_header(
            overview.as_ref(),
            creating,
            branch_pending,
            is_busy,
            theme,
            cx,
        );
        let input_row = self.render_branch_input_row(creating, can_create_typed, &typed, theme, cx);

        let mut body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(header)
            .child(input_row);

        if let Some(err) = branch_error {
            body = body.child(
                div()
                    .w_full()
                    .px(px(6.))
                    .py(px(4.))
                    .rounded(MedalTheme::radius_sm())
                    .bg(theme.danger_subtle)
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.danger)
                    .child(err),
            );
        }

        if creating {
            let head = overview
                .as_ref()
                .and_then(|ov| ov.branch.as_deref())
                .or(fallback_branch.as_deref())
                .unwrap_or("HEAD");
            return body.child(Self::render_branch_create_hint(
                &typed,
                name_exists,
                head,
                theme,
            ));
        }

        let needle = typed.to_lowercase();
        let list_max_h = px(220.).min((viewport_height - px(180.)).max(px(80.)));
        body = body.child(Self::render_branch_list(
            overview.as_ref(),
            &needle,
            disabled,
            list_max_h,
            theme,
            cx,
        ));

        if is_git_repo && !disabled {
            body = body
                .child(chrome::divider(theme))
                .child(Self::render_branch_footer_action(
                    can_create_typed,
                    &typed,
                    theme,
                    cx,
                ));
        }

        body
    }

    fn render_branch_popover_header(
        overview: Option<&crate::runtime::protocol::GitOverviewView>,
        creating: bool,
        branch_pending: bool,
        is_busy: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let title = if branch_pending {
            "Switching branch…"
        } else if is_busy {
            "Branches · Agent running"
        } else if creating {
            "Create branch"
        } else {
            "Branches"
        };

        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(4.))
            .h(px(22.))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(div().font_weight(FontWeight::MEDIUM).child(title));

        if creating {
            header = header.child(
                chrome::button(
                    "composer-branch-back",
                    "Back",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.branch_input.update(cx, TextEditor::clear);
                    this.exit_branch_create_mode(cx);
                    this.branch_input.update(cx, |ed, cx| ed.focus(window, cx));
                })),
            );
        } else if let Some(ov) = overview.filter(|ov| ov.is_git_repo) {
            let count = ov.branches.len().max(usize::from(ov.branch.is_some()));
            header = header.child(format!("{count} local"));
        }

        header
    }

    fn render_branch_input_row(
        &self,
        creating: bool,
        can_create_typed: bool,
        typed: &str,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let leading = if creating {
            IconName::GitBranch
        } else {
            IconName::Search
        };
        let mut row = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .flex_shrink_0()
                    .pl(px(4.))
                    .child(icons::icon_xs(leading, theme.text_muted)),
            )
            .child(div().flex_1().min_w_0().child(self.branch_input.clone()));

        if creating {
            let create_target = typed.to_owned();
            let mut create_btn = chrome::button(
                "composer-branch-create",
                "Create",
                if can_create_typed {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                },
                ButtonSize::Sm,
                theme,
            )
            .debug_selector(|| "composer-branch-create".into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
            if can_create_typed {
                create_btn = create_btn.on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_branch(&create_target, true, cx);
                }));
            } else {
                create_btn = create_btn.opacity(0.5);
            }
            row = row.child(create_btn);
        }

        row
    }

    fn render_branch_create_hint(
        typed: &str,
        name_exists: bool,
        head: &str,
        theme: &MedalTheme,
    ) -> Div {
        if !typed.is_empty() && name_exists {
            div()
                .px(px(4.))
                .text_size(MedalTheme::text_xs())
                .text_color(theme.warning)
                .child(format!("Branch '{typed}' already exists."))
        } else {
            div()
                .px(px(4.))
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(format!("Creates and switches from {head}"))
        }
    }

    fn render_branch_footer_action(
        can_create_typed: bool,
        typed: &str,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let hover = theme.bg_surface_hover;
        if can_create_typed {
            let create_target = typed.to_owned();
            div()
                .id("composer-branch-create")
                .debug_selector(|| "composer-branch-create".into())
                .flex()
                .w_full()
                .items_center()
                .gap(px(7.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(7.))
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_branch(&create_target, true, cx);
                }))
                .child(icons::icon_sm(IconName::Plus, theme.accent))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("Create branch \"{typed}\"")),
                )
        } else {
            div()
                .id("composer-branch-create-mode")
                .debug_selector(|| "composer-branch-create-mode".into())
                .flex()
                .w_full()
                .items_center()
                .gap(px(7.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(7.))
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .cursor_pointer()
                .hover(move |s| s.bg(hover).text_color(theme.text_primary))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.enter_branch_create_mode(window, cx);
                }))
                .child(icons::icon_sm(IconName::Plus, theme.text_secondary))
                .child("Create new branch…")
        }
    }

    fn render_branch_list(
        overview: Option<&crate::runtime::protocol::GitOverviewView>,
        needle: &str,
        disabled: bool,
        max_h: gpui::Pixels,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let mut list = div()
            .id("composer-branch-list")
            .w_full()
            .max_h(max_h)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(1.));

        let Some(ov) = overview else {
            return list.child(Self::render_branch_empty_note("Loading branches…", theme));
        };
        if !ov.is_git_repo {
            return list.child(Self::render_branch_empty_note(
                "Not a Git repository",
                theme,
            ));
        }

        let candidates: Vec<&str> = if ov.branches.is_empty() {
            ov.branch.as_deref().into_iter().collect()
        } else {
            ov.branches.iter().map(String::as_str).collect()
        };
        let mut shown = 0usize;
        for branch in candidates
            .into_iter()
            .filter(|b| b.to_lowercase().contains(needle))
        {
            shown += 1;
            let current = ov.branch.as_deref() == Some(branch);
            list = list.child(Self::render_branch_row(
                branch, current, disabled, theme, cx,
            ));
        }

        if shown == 0 {
            list = list.child(Self::render_branch_empty_note(
                "No matching branches",
                theme,
            ));
        }
        list
    }

    fn render_branch_empty_note(text: &'static str, theme: &MedalTheme) -> Div {
        div()
            .px(px(8.))
            .py(px(10.))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(text)
    }

    fn render_branch_row(
        branch: &str,
        current: bool,
        disabled: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let hover = theme.bg_surface_hover;
        let name = branch.to_owned();
        let mut row = div()
            .id(SharedString::from(format!("composer-branch-opt-{name}")))
            .debug_selector({
                let name = name.clone();
                move || format!("branch-opt-{name}")
            })
            .flex()
            .w_full()
            .items_center()
            .gap(px(7.))
            .h(px(28.))
            .px(px(8.))
            .rounded(px(7.))
            .text_color(theme.text_primary)
            .child(icons::icon_sm(
                IconName::GitBranch,
                if current {
                    theme.text_primary
                } else {
                    theme.text_muted
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(MedalTheme::mono_font())
                    .text_size(MedalTheme::text_xs())
                    .font_weight(if current {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .child(name.clone()),
            );
        if current {
            row = row
                .bg(theme.bg_surface_active)
                .child(icons::icon_sm(IconName::Check, theme.text_primary));
        } else if !disabled {
            row = row
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_branch(&name, false, cx);
                }));
        }
        row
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
            .gap(px(3.))
            .h(px(28.))
            .px(px(5.))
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

    fn render_status(&self, window: &Window, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let model = &self.session.read(cx).model;
        let project = crate::ui::titlebar::format_workspace_badge_name(&model.workspace_root);
        let hover = theme.bg_surface_hover;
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
                    .child(self.render_branch_control(branch, window, theme, cx))
            })
            .child(div().flex_1().min_w_0())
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
        .size(px(26.))
        .rounded(px(8.))
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.close_all_popovers(cx);
            cx.emit(ComposerEvent::OpenAttachPicker);
        }));

        let model_control = self.render_model_control(model_id, provider_ready, window, theme, cx);
        let effort_control = self.render_effort_control(thinking, window, theme, cx);
        let policy_control = self.render_policy_control(policy_mode, theme, cx);

        let context = self.render_context(window, theme, cx);
        let right = Self::render_action_buttons(is_busy, can_send, theme, cx);
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(2.))
            .px(px(6.))
            .pb(px(8.))
            .child(attach_btn)
            .child(policy_control)
            .child(div().flex_1().min_w_0())
            .child(model_control)
            .child(effort_control)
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
        .size(px(28.))
        .rounded_full()
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.submit_prompt_or_steer(cx);
        }));
        if !can_send {
            send_btn = send_btn.opacity(0.45);
        }

        div().flex().items_center().child(send_btn)
    }
    fn should_show_at_popup(&self, cx: &Context<Self>) -> bool {
        !self.context_open
            && !self.is_branch_menu_open()
            && !self.is_policy_menu_open()
            && !self.is_model_menu_open()
            && !self.is_effort_menu_open()
            && self.at_popup.read(cx).is_open()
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
    fn render_inline_error_banner(
        err: String,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id("composer-inline-error")
            .debug_selector(|| "composer-inline-error".into())
            .w_full()
            .mb(px(6.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(10.0))
            .bg(theme.danger_subtle)
            .border_1()
            .border_color(theme.danger.opacity(0.35))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .child(icons::icon_xs(IconName::AlertTriangle, theme.danger)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.danger)
                            .child(SharedString::from(err)),
                    ),
            )
            .child(
                chrome::svg_icon_button_sized(
                    "composer-inline-error-dismiss",
                    IconName::X,
                    px(12.0),
                    ButtonVariant::Ghost,
                    theme,
                )
                .debug_selector(|| "composer-inline-error-dismiss".into())
                .size(px(20.0))
                .flex_shrink_0()
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.inline_error = None;
                    cx.notify();
                })),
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
        let can_send = !self.editor.read(cx).text().trim().is_empty() || !attachments.is_empty();
        let popup_open = self.should_show_at_popup(cx);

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
                    .px(px(14.0))
                    .py(px(10.0))
                    .flex()
                    .items_start()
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

        if let Some(err) = self.inline_error.clone() {
            anchor = anchor.child(Self::render_inline_error_banner(err, &theme, cx));
        }

        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .px(MedalTheme::space_3())
            .pt(MedalTheme::space_2())
            .pb(MedalTheme::space_3())
            .child(
                anchor
                    .child(card)
                    .child(self.render_status(window, &theme, cx)),
            )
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
        app_state: Entity<AppState>,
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
        use crate::state::types::DesktopPreferences;

        let events: Rc<RefCell<Vec<ComposerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();
        let app_slot: Rc<RefCell<Option<Entity<AppState>>>> = Rc::new(RefCell::new(None));
        let app_slot_clone = app_slot.clone();
        let session_slot: Rc<RefCell<Option<Entity<SessionViewModel>>>> =
            Rc::new(RefCell::new(None));
        let session_slot_clone = session_slot.clone();
        let ws_buf = ws_root.to_path_buf();
        let prefill_owned = prefill.map(str::to_owned);
        let index_owned = index.cloned();

        let (composer, vcx) = cx.add_window_view(|window, cx| {
            let app_state = AppState::create(DesktopPreferences::default(), cx);
            *app_slot_clone.borrow_mut() = Some(app_state.clone());
            let session = cx.new(|_cx| {
                let mut vm = SessionViewModel::new(TabId::new(), ws_buf.clone());
                vm.composer_prefill.clone_from(&prefill_owned);
                vm
            });
            *session_slot_clone.borrow_mut() = Some(session.clone());
            let view = ComposerView::new(app_state, session, index_owned.clone(), cx);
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
        let app_state = app_slot.borrow().clone().expect("app_state entity");
        let session = session_slot.borrow().clone().expect("session entity");
        ComposerTestFixture {
            app_state,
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
            ..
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
            ..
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
        use crate::state::types::DesktopPreferences;

        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        let session_a =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/a"), cx));
        let session_b =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/b"), cx));

        let composer = cx.new(|cx| ComposerView::new(app_state, session_a.clone(), None, cx));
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
    fn branch_popover_lists_switches_creates_and_handles_errors(cx: &mut TestAppContext) {
        use crate::runtime::protocol::{BridgeEvent, GitOverviewView};

        let ComposerTestFixture {
            session,
            composer,
            events,
            vcx,
            ..
        } = setup_composer_fixture(Path::new("/tmp/project"), None, None, cx);

        session.update(vcx, |vm, cx| {
            vm.model.git_branch = Some("main".to_owned());
            vm.model.git_overview = Some(GitOverviewView {
                is_git_repo: true,
                branches: vec!["main".to_owned(), "desktop".to_owned()],
                branch: Some("main".to_owned()),
                ..GitOverviewView::default()
            });
            cx.notify();
        });
        vcx.run_until_parked();

        let branch_btn = vcx.debug_bounds("composer-branch").unwrap();
        vcx.simulate_click(branch_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();

        assert!(composer.read_with(vcx, |v, _| v.is_branch_menu_open()));
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::RefreshGitOverview)]
        ));
        let popover = vcx.debug_bounds("branch-popover").unwrap();
        assert!(
            popover.top() < branch_btn.top()
                && (popover.left() - branch_btn.left()).abs() <= px(1.),
            "{popover:?} {branch_btn:?}"
        );

        // Clicking another branch dispatches SwitchGitBranch(create: false) and closes on success.
        events.borrow_mut().clear();
        let desktop_opt = vcx.debug_bounds("branch-opt-desktop").unwrap();
        vcx.simulate_click(desktop_opt.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::SwitchGitBranch {
                name,
                create: false
            })] if name == "desktop"
        ));

        session.update(vcx, |vm, cx| {
            let mut ov = vm.model.git_overview.clone().unwrap();
            ov.branch = Some("desktop".to_owned());
            let _ = vm.apply_event(BridgeEvent::GitBranchFinished(Ok(ov)), cx);
        });
        vcx.run_until_parked();
        assert!(!composer.read_with(vcx, |v, _| v.is_branch_menu_open()));

        // Reopen, type a new branch name, and create via quick-create row.
        vcx.simulate_click(branch_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        events.borrow_mut().clear();
        composer.update(vcx, |view, cx| {
            view.branch_editor()
                .update(cx, |ed, cx| ed.set_text("feat/popover", cx));
        });
        vcx.run_until_parked();

        let create_row = vcx.debug_bounds("composer-branch-create").unwrap();
        vcx.simulate_click(create_row.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::SwitchGitBranch {
                name,
                create: true
            })] if name == "feat/popover"
        ));

        // Failed branch switch keeps popover open to surface the error.
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::GitBranchFinished(Err("uncommitted changes".to_owned())),
                cx,
            );
        });
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.is_branch_menu_open()));

        // Explicit create mode submits via Enter and Escape dismisses cleanly.
        composer.update(vcx, |view, cx| {
            view.branch_editor().update(cx, TextEditor::clear);
        });
        vcx.run_until_parked();
        let create_mode_btn = vcx.debug_bounds("composer-branch-create-mode").unwrap();
        vcx.simulate_click(create_mode_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        events.borrow_mut().clear();
        composer.update(vcx, |view, cx| {
            view.branch_editor()
                .update(cx, |ed, cx| ed.set_text("fix/scrollbar", cx));
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::SwitchGitBranch {
                name,
                create: true
            })] if name == "fix/scrollbar"
        ));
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
            ..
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

    #[gpui::test]
    #[allow(clippy::too_many_lines)]
    fn model_and_effort_upward_menus_are_separate_and_show_only_enabled_models(
        cx: &mut TestAppContext,
    ) {
        use medal_protocol::{ReasoningEffort, WireProtocol};

        let ComposerTestFixture {
            app_state,
            session,
            composer,
            events,
            vcx,
        } = setup_composer_fixture(Path::new("/tmp/project"), None, None, cx);

        let catalog = vec![
            CatalogModelChoice {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-sonnet-5-6".to_owned(),
                display_name: "Claude Sonnet 5.6".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                context_window: 200_000,
                max_output_tokens: 16_384,
                supports_thinking: true,
                pricing: None,
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            },
            CatalogModelChoice {
                provider_id: "openai".to_owned(),
                model_id: "gpt-6.3".to_owned(),
                display_name: "GPT 6.3".to_owned(),
                protocol: WireProtocol::OpenAiResponses,
                context_window: 400_000,
                max_output_tokens: 32_768,
                supports_thinking: true,
                pricing: None,
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            },
            CatalogModelChoice {
                provider_id: "deepseek".to_owned(),
                model_id: "deepseek-r2".to_owned(),
                display_name: "DeepSeek R2".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_thinking: true,
                pricing: None,
                auth_ready: false,
                auth_tag: None,
            },
        ];

        app_state.update(vcx, |state, cx| {
            state.set_catalog(catalog, Vec::new(), Vec::new(), cx);
        });
        session.update(vcx, |vm, cx| {
            vm.model.provider_ready = true;
            vm.model.provider_id = "anthropic".to_owned();
            vm.model.model_id = "claude-sonnet-5-6".to_owned();
            vm.model.thinking = ThinkingConfig::adaptive(ReasoningEffort::Medium);
            vm.model.revisions.bump_header();
            vm.model.revisions.bump_composer();
            cx.notify();
        });
        vcx.run_until_parked();

        // Model and effort triggers are separate controls on the same row.
        let model_btn = vcx.debug_bounds("composer-model").unwrap();
        let effort_btn = vcx.debug_bounds("composer-effort").unwrap();
        assert_eq!(model_btn.center().y, effort_btn.center().y);
        assert!(model_btn.right() <= effort_btn.left());

        // With zero models enabled in Settings, model upward menu shows empty state + Settings CTA.
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.is_model_menu_open()));
        let model_menu = vcx.debug_bounds("model-menu").unwrap();
        assert!(
            model_menu.top() < model_btn.top(),
            "{model_menu:?} {model_btn:?}"
        );
        assert!(
            vcx.debug_bounds("model-opt-anthropic/claude-sonnet-5-6")
                .is_none()
        );
        let open_settings_btn = vcx.debug_bounds("model-menu-open-settings").unwrap();
        events.borrow_mut().clear();
        vcx.simulate_click(open_settings_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!composer.read_with(vcx, |v, _| v.is_model_menu_open()));
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::OpenModelsSettings]
        ));

        // Enable two models in Settings -> only those two appear in the upward model menu.
        app_state.update(vcx, |state, cx| {
            state.set_model_enabled("anthropic/claude-sonnet-5-6", true, cx);
            state.set_model_enabled("openai/gpt-6.3", true, cx);
        });
        vcx.run_until_parked();

        let model_btn = vcx.debug_bounds("composer-model").unwrap();
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("model-opt-anthropic/claude-sonnet-5-6")
                .is_some()
        );
        let gpt_opt = vcx.debug_bounds("model-opt-openai/gpt-6.3").unwrap();
        assert!(
            vcx.debug_bounds("model-opt-deepseek/deepseek-r2").is_none(),
            "disabled catalog models must not appear in the composer model menu"
        );

        events.borrow_mut().clear();
        vcx.simulate_click(gpt_opt.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!composer.read_with(vcx, |v, _| v.is_model_menu_open()));
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::SwitchModel { model })]
                if model == "openai/gpt-6.3"
        ));

        // Clicking the model trigger a second time toggles the popover closed.
        let model_btn = vcx.debug_bounds("composer-model").unwrap();
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.is_model_menu_open()));
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!composer.read_with(vcx, |v, _| v.is_model_menu_open()));

        // Clicking effort opens its own upward menu, toggles closed on second click, and switches
        // thinking effort independently.
        let effort_btn = vcx.debug_bounds("composer-effort").unwrap();
        vcx.simulate_click(effort_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.is_effort_menu_open()));
        vcx.simulate_click(effort_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!composer.read_with(vcx, |v, _| v.is_effort_menu_open()));

        vcx.simulate_click(effort_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.is_effort_menu_open()));
        let effort_menu = vcx.debug_bounds("effort-menu").unwrap();
        assert!(
            effort_menu.top() < effort_btn.top(),
            "{effort_menu:?} {effort_btn:?}"
        );

        let high_opt = vcx.debug_bounds("effort-High").unwrap();
        events.borrow_mut().clear();
        vcx.simulate_click(high_opt.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!composer.read_with(vcx, |v, _| v.is_effort_menu_open()));
        assert!(matches!(
            events.borrow().as_slice(),
            [ComposerEvent::SendCommand(UiCommand::SetThinking { thinking })]
                if *thinking == ThinkingConfig::adaptive(ReasoningEffort::High)
        ));

        // Even when the current session's provider is unready, clicking the model pill opens
        // the popover if at least one enabled model has ready credentials.
        session.update(vcx, |vm, cx| {
            vm.model.provider_ready = false;
            vm.model.revisions.bump_composer();
            cx.notify();
        });
        vcx.run_until_parked();
        let model_btn = vcx.debug_bounds("composer-model").unwrap();
        events.borrow_mut().clear();
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.is_model_menu_open()));
        assert_eq!(events.borrow().len(), 0);
    }

    #[gpui::test]
    fn config_error_surfaces_inline_above_composer_only_when_settings_closed(
        cx: &mut TestAppContext,
    ) {
        use crate::runtime::protocol::BridgeEvent;

        let ComposerTestFixture {
            app_state,
            session,
            composer,
            vcx,
            ..
        } = setup_composer_fixture(Path::new("/tmp/project"), None, None, cx);

        let model_top_before = vcx.debug_bounds("composer-model").unwrap().top();

        // When Settings modal is open, ConfigError stays inside Settings rather than duplicating
        // above the composer.
        app_state.update(vcx, |state, cx| {
            state.open_modal(ActiveModal::Settings, cx);
        });
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::ConfigError("invalid setting in modal".to_owned()),
                cx,
            );
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("composer-inline-error").is_none());
        assert_eq!(composer.read_with(vcx, |v, _| v.inline_error.clone()), None);

        // When no Settings modal is open (e.g. switching to an unconfigured model from Composer),
        // ConfigError renders as a dismissible banner above the composer without transcript noise.
        app_state.update(vcx, |state, cx| {
            state.close_modal(cx);
        });
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::ConfigError("Failed to switch model: missing API key".to_owned()),
                cx,
            );
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("composer-inline-error").is_some());
        assert!(vcx.debug_bounds("composer-model").unwrap().top() > model_top_before);
        assert_eq!(session.read_with(vcx, |vm, _| vm.model.items.len()), 0);

        let dismiss = vcx.debug_bounds("composer-inline-error-dismiss").unwrap();
        vcx.simulate_click(dismiss.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(composer.read_with(vcx, |v, _| v.inline_error.clone()), None);
        assert_eq!(
            vcx.debug_bounds("composer-model").unwrap().top(),
            model_top_before
        );
    }

    #[gpui::test]
    fn context_popover_renders_metric_tiles_and_compaction_without_ellipsis_collapse(
        cx: &mut TestAppContext,
    ) {
        use medal_core::{ContextBreakdown, ContextBudget, SessionStatus, TokenEstimateSource};
        use medal_protocol::{SessionId, TokenUsage};

        let ComposerTestFixture {
            session,
            composer,
            vcx,
            ..
        } = setup_composer_fixture(Path::new("/tmp/project"), None, None, cx);
        vcx.simulate_resize(gpui::size(px(1200.), px(820.)));

        let usage = TokenUsage {
            input_tokens: 14_800,
            output_tokens: 3_400,
            cache_read_tokens: 52_400,
            cache_write_tokens: 0,
        };
        session.update(vcx, |vm, cx| {
            vm.model.cumulative_usage = usage;
            vm.model.status = Some(SessionStatus {
                session_id: SessionId::new(),
                title: Some("你好".to_owned()),
                workspace_root: Some("/tmp/project".to_owned()),
                model: "deepseek-v4.1-flash".to_owned(),
                provider: Some("my-gateway".to_owned()),
                head_entry_id: None,
                policy_mode: PolicyMode::Standard,
                thinking: ThinkingConfig::disabled(),
                budget: ContextBudget::default(),
                cumulative_usage: usage,
                context: ContextBreakdown {
                    system_prompt_tokens: 2_300,
                    tools_tokens: 7_400,
                    compaction_summary_tokens: 0,
                    messages_tokens: 15_200,
                    total_estimated_tokens: 24_900,
                    estimate_source: TokenEstimateSource::AnchoredUsage,
                    context_window: 200_000,
                    effective_input_limit: 191_800,
                    compaction_trigger_tokens: 153_400,
                    utilization_percent: 12,
                    needs_compaction: false,
                    checkpoint_id: None,
                    active_message_count: 8,
                    active_entry_count: 16,
                    total_dag_entries: 18,
                },
                todos: Vec::new(),
            });
            vm.model.revisions.bump_context();
            cx.notify();
        });
        vcx.run_until_parked();

        // Bottom-right context token button was removed.
        assert!(vcx.debug_bounds("composer-tokens").is_none());

        let ctx_btn = vcx.debug_bounds("composer-context").unwrap();
        vcx.simulate_click(ctx_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(composer.read_with(vcx, |v, _| v.context_open));

        let popover = vcx.debug_bounds("context-popover").unwrap();
        for (selector, val_selector) in [
            ("context-metric-io", "context-metric-io-value"),
            ("context-metric-cache", "context-metric-cache-value"),
            ("context-metric-cost", "context-metric-cost-value"),
            ("context-metric-source", "context-metric-source-value"),
        ] {
            let tile = vcx.debug_bounds(selector).unwrap();
            let val = vcx.debug_bounds(val_selector).unwrap();
            assert!(tile.size.width >= px(140.), "{selector}: {tile:?}");
            assert!(val.size.width >= px(120.), "{val_selector}: {val:?}");
            assert!(
                tile.bottom() <= popover.bottom(),
                "{selector} clipped: {tile:?} vs {popover:?}"
            );
        }

        let compact_btn = vcx.debug_bounds("context-compact-btn").unwrap();
        assert!(
            compact_btn.bottom() <= popover.bottom(),
            "Compact Now button must be fully visible inside context popover: {compact_btn:?} vs {popover:?}"
        );
    }

    #[gpui::test]
    fn insert_at_reference_respects_selection_and_preserves_edge_spaces(cx: &mut TestAppContext) {
        let ComposerTestFixture { composer, vcx, .. } =
            setup_composer_fixture(Path::new("/tmp/project"), None, None, cx);

        // Case 1: Replacing selected "world" after a space must NOT insert a double space.
        composer.update_in(vcx, |view, window, cx| {
            window.activate_window();
            view.editor
                .update(cx, |ed, cx| ed.set_text("hello world", cx));
            view.focus_editor(window, cx);
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("shift-left shift-left shift-left shift-left shift-left");
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor.read(cx).selected_byte_range(), 6..11);
        });
        composer.update_in(vcx, |view, window, cx| {
            view.insert_at_reference("src/lib.rs", false, window, cx);
        });
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor.read(cx).text(), "hello @src/lib.rs ");
        });

        // Case 2: Replacing an entire selection starting at byte 0 must NOT prepend a leading space.
        composer.update_in(vcx, |view, window, cx| {
            view.editor.update(cx, |ed, cx| ed.set_text("hello", cx));
            view.focus_editor(window, cx);
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("shift-left shift-left shift-left shift-left shift-left");
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor.read(cx).selected_byte_range(), 0..5);
        });
        composer.update_in(vcx, |view, window, cx| {
            view.insert_at_reference("src/lib.rs", false, window, cx);
        });
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor.read(cx).text(), "@src/lib.rs ");
        });

        // Case 3: Filenames with leading/trailing spaces are preserved and quoted verbatim.
        composer.update_in(vcx, |view, window, cx| {
            view.editor.update(cx, TextEditor::clear);
            view.insert_at_reference(" lead.txt", false, window, cx);
        });
        vcx.run_until_parked();
        composer.read_with(vcx, |view, cx| {
            assert_eq!(view.editor.read(cx).text(), "@\" lead.txt\" ");
        });
    }
}
